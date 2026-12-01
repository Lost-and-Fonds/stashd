"""Validate the real Input host with the published PHP SDK and a malformed-wire peer."""

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import tempfile

from acceptance import BIN, PROJECT, application, await_state, child, cli, reply, run


SDK = ("v0.4.0", "dc1807ed302b54683455ba442dad2f7a14f99862")
API = ("v0.19.1", "48e8a1f82def769d919283c744b241daa02bda86")


def copy_sdk(fixture, package):
    lock = json.loads((fixture / "composer.lock").read_bytes())
    pins = {p["name"]: (p["version"], p["source"]["reference"]) for p in lock["packages"]}
    assert pins == {"stashd/php-sdk": SDK, "stashd/plugin-api": API}
    for name, (_, expected) in pins.items():
        directory = fixture / "vendor" / name
        assert run("git", "-C", str(directory), "rev-parse", "HEAD").stdout.strip() == expected
        assert run("git", "-C", str(directory), "status", "--porcelain").stdout == ""
    package.mkdir()
    for name in ("input.php", "stashd-plugin.json"):
        shutil.copy2(fixture / name, package)
    shutil.copytree(fixture / "vendor", package / "vendor", ignore=shutil.ignore_patterns(".git"))


def reject(env, expected, *args):
    failure = cli(env, *args, check=False)
    assert failure.returncode != 0 and expected in failure.stderr + failure.stdout, failure


def sdk_contract(env, fixture, workspace):
    package = workspace / "sdk"
    copy_sdk(fixture, package)
    receipt = reply(env, "plugin:install", str(package))
    old = receipt["revision"]
    assert receipt == {"id": "minimal-input", "version": "1.0.0", "components": ["input"], "revision": old}
    assert reply(env, "plugin:install", str(package)) == receipt

    def invoke(revision, method, source):
        reply_value = reply(env, "input:external", "minimal-input", revision, "input", method, source)
        assert reply_value["revision"] == revision
        return reply_value

    probe = invoke(old, "can-resolve", "fixture:binary")
    assert probe["result"] is True
    resolved = invoke(old, "resolve", "fixture:binary")
    assert probe["invocation"] != resolved["invocation"] and resolved["result"]["ok"]["id"] == "binary"
    assert invoke(old, "can-resolve", "fixture:unknown")["result"] is False
    assert invoke(old, "resolve", "fixture:unknown")["result"]["error"]["tag"] == "unsupported"

    # An alternative immutable package cannot affect the previously selected revision.
    manifest = package / "stashd-plugin.json"
    manifest.write_text(manifest.read_text().replace("1.0.0", "1.0.1"))
    entry = package / "input.php"
    entry.write_text(entry.read_text().replace("fixture:binary", "fixture:changed"))
    new = reply(env, "plugin:install", str(package))["revision"]
    assert new != old
    assert invoke(old, "resolve", "fixture:binary")["result"]["ok"]["id"] == "binary"
    assert invoke(new, "can-resolve", "fixture:binary")["result"] is False
    assert invoke(new, "can-resolve", "fixture:changed")["result"] is True
    installed = Path(env["STASHD_PLUGIN_ROOT"]) / new / "input.php"
    installed.chmod(0o700)
    with installed.open("ab") as stream:
        stream.write(b"\n")
    reject(env, "absent or has changed", "input:external", "minimal-input", new, "input", "can-resolve", "fixture:changed")
    assert invoke(old, "can-resolve", "fixture:binary")["result"] is True
    print("Published unmodified PHP SDK probe/resolve and exact revision checks: passed", flush=True)


def host_pids(arguments):
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            items = path.read_bytes().rstrip(b"\0").split(b"\0")
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        if items == arguments:
            yield int(path.parent.name)


def peer_contract(env, peer_file, workspace):
    package = workspace / "peer"
    package.mkdir()
    entry = package / f"input-{workspace.name}"
    shutil.copy2(peer_file, entry)
    entry.chmod(0o700)
    mode = package / "mode"
    mode.write_text("exit\n")
    manifest = package / "stashd-plugin.json"

    def declare(artifact, contract="stashd:plugin@0.19.0"):
        manifest.write_text(json.dumps({
            "id": "peer", "version": "1", "contract": contract,
            "components": {"input": {"world": "input-world", "artifact": artifact}},
        }))

    def install():
        return reply(env, "plugin:install", str(package))["revision"]

    def invocation(revision, method="can-resolve", reference="synthetic", timeout=10):
        return ("input:external", "peer", revision, "input", method, reference, "--timeout", str(timeout))

    declare(entry.name, "stashd:plugin@0.18.0")
    reject(env, "Unsupported plugin wire contract", "plugin:install", str(package))
    declare("../escape")
    reject(env, "escapes its package", "plugin:install", str(package))
    secret = workspace / "host-secret"
    secret.write_text("outside")
    alias = package / "alias"
    alias.symlink_to(secret)
    declare(alias.name)
    reject(env, "link escapes its root", "plugin:install", str(package))
    alias.unlink()
    alias.symlink_to(entry.name)
    declare(f"not-there/.././{alias.name}")
    manifest.write_text(manifest.read_text().replace('"id": "peer"', '"id": "peer", "\\u0069d": "duplicate"'))
    reject(env, "duplicate JSON member", "plugin:install", str(package))
    declare(f"not-there/.././{alias.name}")
    for name, expected in [
        ("malformed", "duplicate JSON member"), ("oversized", "RPC frame exceeds"),
        ("exit", "unexpected end of file"), ("wrong-invocation", "Unexpected RPC invocation"),
    ]:
        mode.write_text(name)
        reject(env, expected, *invocation(install()))

    mode.write_text("log")
    revision = install()
    assert reply(env, *invocation(revision, "resolve"))["result"]["error"]["tag"] == "unsupported"
    reject(env, "Unexpected or excessive RPC capability call", *invocation(revision))
    # Advertises 4096 bytes: a larger request must be rejected before transmission.
    reject(env, "RPC frame exceeds peer limit", *invocation(revision, reference="a" * 4096))

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        (package / "port").write_text(str(listener.getsockname()[1]))
        mode.write_text("sandbox")
        revision = install()
        env = {**env, "STASHD_HOST_TEST_SECRET": "host-only"}
        result = run(
            "/bin/bash", "-c", 'exec 9<"$1"; shift; exec "$@"',
            "fd-probe", str(secret), str(BIN), *invocation(revision, reference=str(secret)), env=env,
        )
        assert json.loads(result.stdout)["result"] is True
        assert not (Path(env["STASHD_PLUGIN_ROOT"]) / revision / "write-check").exists()

    mode.write_text("timeout")
    revision = install()
    argv = [b"php", f"/plugin/{entry.name}".encode()]
    with child(env, *invocation(revision, timeout=3)) as process:
        peers = await_state(lambda: list(host_pids(argv)))
        stdout, stderr = process.communicate(timeout=8)
        assert process.returncode != 0 and "invocation timed out" in stdout + stderr
        await_state(lambda: all(not Path(f"/proc/{pid}").exists() for pid in peers))

    wrapper = package / "entrypoint"
    wrapper.write_text(f"#!/bin/sh\n/usr/bin/sleep 57 &\nexec /usr/bin/php /plugin/{entry.name}\n")
    wrapper.chmod(0o700)
    declare(wrapper.name)
    with child(env, *invocation(install())) as process:
        peers = await_state(lambda: list(host_pids([b"/usr/bin/php", f"/plugin/{entry.name}".encode()])))
        assert len(peers) == 1
        pid = peers[0]
        children = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
        assert len(children) == 1
        process.send_signal(signal.SIGTERM)
        stdout, stderr = process.communicate(timeout=5)
        assert process.returncode != 0 and "invocation cancelled" in stdout + stderr
        await_state(lambda: all(not Path(f"/proc/{p}").exists() for p in [pid, *children]))
    print("Malformed wire, manifest, sandbox boundary, deadline and cancellation/child cleanup: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sdk_fixture", type=Path, help="Unmodified published SDK example with independently installed vendor tree")
    parser.add_argument("peer_file", type=Path, help="Independent Core external-input-peer.php fixture")
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="plugins-", dir=local) as folder:
        workspace = Path(folder)
        store = workspace / "store"
        store.mkdir(mode=0o700)
        env = {**application(workspace / "unused"), "STASHD_PLUGIN_ROOT": str(store)}
        sdk_contract(env, args.sdk_fixture, workspace)
        peer_contract(env, args.peer_file, workspace)


if __name__ == "__main__":
    main()
