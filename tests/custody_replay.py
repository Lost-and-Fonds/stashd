"""Measure eager custody replay after building a mixed retained history via Core."""

import argparse
import hashlib
import json
from pathlib import Path
import tempfile
import time
from uuid import uuid4

from acceptance import PROJECT
from custody_acceptance import Vault


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    args = parser.parse_args()
    sizes = (64 * 1024, 4 * 1024**2, 16 * 1024**2, 64 * 1024**2)
    with tempfile.TemporaryDirectory(prefix="custody-replay-", dir=PROJECT / ".local") as folder:
        vault = Vault(Path(folder) / "vault", args.fault_binary.resolve())
        data = [Path(folder) / f"component-{index}" for index in range(len(sizes))]
        for index, (path, size) in enumerate(zip(data, sizes)):
            path.write_bytes(hashlib.shake_256(f"payload-{index}".encode()).digest(size))
        receipt_sample = None
        with vault.authority():
            for index in range(24):
                scope = str(uuid4())
                grant = vault.submit("activate", **vault.activation(scope, maximum=max(sizes)))
                for component, source in enumerate(data[:4 if index % 3 == 0 else 3]):
                    vault.source = source
                    key = {"asset": "mixed", "component": f"file-{component}"}
                    prepared = vault.prepare(scope, grant, key=key)
                    vault.submit("renew", scope=scope, grant=grant, lease_ms=60_000)
                    receipt = vault.submit("accept", **vault.checkpoint(scope, grant, prepared))
                    if index == 0 and component == 3:
                        receipt_sample = (scope, key, receipt, prepared["id"])
                vault.submit("settle", scope=scope, grant=grant, watermark=receipt["sequence"], outcome="complete")
        prepared = vault.journal / "prepared"
        payload_bytes = sum(path.stat().st_size for path in prepared.glob("*/payload"))
        record_count = len(list((vault.journal / "scopes").glob("*/[0-9]*.json")))
        scope, key, expected, payload = receipt_sample
        timings = []
        for _ in range(3):
            start = time.perf_counter()
            with vault.authority() as owner:
                ready = round((time.perf_counter() - start) * 1000, 1)
                recovery = vault.submit("status")["recovery"]
                assert (recovery["scopes"], recovery["records"], recovery["payload_bytes"]) == (24, record_count, payload_bytes)
                assert vault.submit("receipt", scope=scope, key=key) == expected
                rss = int(next(line for line in Path(f"/proc/{owner.pid}/status").read_text().splitlines()
                               if line.startswith("VmRSS:")).split()[1])
                timings.append({"ready_ms": ready, "replay_ms": recovery["milliseconds"], "rss_kib": rss})
        assert hashlib.sha512((prepared / payload / "payload").read_bytes()).hexdigest() == expected["evidence"]["digest"]
        print(json.dumps({"scopes": 24, "components": 80, "records": record_count,
                          "payload_bytes": payload_bytes, "runs": timings}, indent=2))


if __name__ == "__main__":
    main()
