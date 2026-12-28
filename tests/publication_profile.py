"""Measure fresh synchronized progressive publication; never use a production Vault."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import signal
import tempfile
import time
from uuid import uuid4

from acceptance import run
from custody_acceptance import reap
from progressive_custody_acceptance import change, update
from publication_acceptance import physical
from supported_custody import SupportedVault, served


class ProfileVault(SupportedVault):
    def cli(self, *args, check=True, extra=None):
        return run(str(self.binary), *args, env={**self.env, **(extra or {})}, check=check, timeout=1800)


def measure(vault, size):
    scope = str(uuid4())
    key = {'asset': 'media', 'component': 'video'}
    digest = hashlib.sha512()
    source = random.Random(42)
    with vault.source.open('wb') as f:
        for offset in range(0, size, 1 << 20):
            block = source.randbytes(min(size - offset, 1 << 20))
            f.write(block)
            digest.update(block)
    with served(vault) as process:
        grant = vault.submit('activate', **vault.activation(scope, maximum=size, lease=300_000), progressive='new')
        update(vault, scope, grant, 0, [
            {'declare-asset': {'asset': 'media', 'size': {'exact': size}}}, change(key, size),
        ], basis='synthetic-42')
        prepared = vault.prepare(scope, grant, key)
        receipt = vault.submit('checkpoint', **vault.checkpoint(scope, grant, prepared), descriptor={
            'reference': uuid4().hex, 'media_type': 'application/octet-stream', 'size_bytes': size, 'metadata': [],
        })
        assert receipt['evidence']['digest'] == digest.hexdigest()
        update(vault, scope, grant, 1, [
            {'seal-asset': {'asset': 'media', 'coverage': 'complete'}}, {'seal-scope': 'complete'},
        ])
        vault.submit('settle-acquisition', scope=scope, grant=grant, terminal={'revision': 2, 'outcome': 'complete'})
        start = time.monotonic_ns()
        result = vault.submit('publish', scope=scope)
        elapsed = time.monotonic_ns() - start
        assert result['status'] == 'preserved' and result['transaction_id'] == scope
        assert vault.submit('publish', scope=scope) == result
        reap(process, signal.SIGTERM)
    item = result['item']['object_id']
    physical(vault.root, item, 'v1')
    document = json.loads(vault.cli('item:inspect', item, 'v1').stdout)
    pin, = document['pins']
    assert pin['version'] == 'v1'
    inventory = physical(vault.root, pin['object_id'], 'v1')
    assert digest.hexdigest() in inventory['versions']['v1']['state']
    audit = json.loads(vault.cli('vault:audit-transactions').stdout)
    assert audit['state'] == 'released' and audit['custody_files'] == 0
    print(json.dumps(dict(bytes=size, sha512=digest.hexdigest(), publication_ns=elapsed)), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('scratch', type=Path)
    parser.add_argument('--bytes', type=int, default=77_732_584)
    parser.add_argument('--samples', type=int, default=3)
    args = parser.parse_args()
    if not __debug__ or os.geteuid() == 0 or not 0 < args.bytes <= 128 << 20 or not 1 <= args.samples <= 20:
        parser.error('Use assertions, non-root, 1–128 MiB maximum and 1–20 samples')
    root = args.scratch.resolve(strict=True)
    if root.stat().st_uid != os.geteuid() or root.stat().st_mode & 0o077:
        parser.error('Use a private, service-owned disposable directory')
    os.umask(0o077)
    for _ in range(args.samples):
        with tempfile.TemporaryDirectory(dir=root) as d:
            measure(ProfileVault(Path(d) / 'vault', args.binary.resolve(strict=True)), args.bytes)


if __name__ == '__main__':
    main()
