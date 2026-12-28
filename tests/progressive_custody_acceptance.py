"""Exercise progressive authority decisions through real Core processes."""

import argparse
import json
from pathlib import Path
import signal
import tempfile
from uuid import uuid4

from custody_acceptance import KEY, PAYLOAD, Vault, encoded, reap, sha512, stopped
from publication_acceptance import object_path, physical


def consent(kind):
    return {kind: {"message": "Checked the pinned source edition", "evidence": []}}


def change(key, size):
    return {"declare-component": {"key": key, "exact_bytes": size}}


def update(vault, scope, grant, revision, changes=(), *, basis=None, continuation="keep", **failure):
    return vault.submit(
        "update-expectations", scope=scope, grant=grant,
        update={"base_revision": revision, "capture_basis": basis,
                "changes": list(changes), "continuation": continuation}, **failure,
    )


def checkpoint(vault, scope, grant, key, continuation="keep"):
    prepared = vault.prepare(scope, grant, key)
    return dict(
        scope=scope, grant=grant, prepared=prepared["id"], continuation=continuation,
        descriptor={"reference": uuid4().hex, "media_type": "application/octet-stream",
                    "size_bytes": len(PAYLOAD), "metadata": []},
    )


def acceptance(vault):
    scope = str(uuid4())
    second = {"asset": "book", "component": "metadata"}
    missing = {"asset": "book", "component": "auxiliary"}
    with vault.authority(pause="custody-before-reply") as leader:
        offer = vault.activation(scope)
        grant = vault.submit("activate", **offer, progressive="new")
        assert vault.submit("activate", **offer, progressive="new") == grant
        declarations = [
            {"declare-asset": {"asset": "book", "size": {"estimated": 1024}}},
            change(KEY, len(PAYLOAD)), change(second, len(PAYLOAD)),
        ]
        assert update(vault, scope, grant, 0, declarations, basis="edition-1")["revision"] == 1
        first = checkpoint(vault, scope, grant, KEY, {"set": "first-page"})
        with vault.process("custody:request", encoded({"op": "checkpoint", **first})) as caller:
            stopped(leader)
            reap(leader, signal.SIGKILL)
            assert caller.communicate(timeout=10)[0] == ""

    with vault.authority():
        receipt = vault.submit("receipt", scope=scope, key=KEY)
        assert receipt["evidence"]["digest"] == sha512(PAYLOAD)
        interrupted = vault.submit("publish", scope=scope)
        assert interrupted["status"] == "partial"
        assert vault.submit("publish", scope=scope) == interrupted
        assert "progressive_terminal" not in vault.submit("inspect", scope=scope)
        stale = dict(first)
        vault.submit("checkpoint", **stale, error="Stale", kind="stale-authority")
        wrong_namespace = vault.activation(scope, epoch=1)
        wrong_namespace["binding"] = {**wrong_namespace["binding"], "producer": "other"}
        vault.submit("activate", **wrong_namespace, progressive="resume",
                     error="binding or epoch", kind="conflict")
        wrong_source = vault.activation(scope, epoch=1)
        wrong_source["binding"] = {**wrong_source["binding"], "source": "other-edition"}
        vault.submit("activate", **wrong_source, progressive="resume",
                     error="binding or epoch", kind="conflict")
        grant = vault.submit("activate", **vault.activation(scope, epoch=1), progressive="resume")
        snapshot = vault.submit("acquisition-state", scope=scope, grant=grant,
                                stamp=None, offset=0)
        assert snapshot["position"]["continuation"] == "first-page"
        page = vault.submit("acquisition-state", scope=scope, grant=grant,
                            stamp=snapshot["stamp"], offset=2)
        assert page["entry"]["receipt"] == receipt
        vault.submit("check-component", scope=scope, grant=grant, key=KEY,
                     error="confirmation", kind="resume-required")
        vault.submit("confirm-resume", scope=scope, grant=grant, capture_basis="wrong",
                     compatibility=consent("compatible"), error="differs", kind="conflict")
        for _ in range(2):
            vault.submit("confirm-resume", scope=scope, grant=grant, capture_basis="edition-1",
                         compatibility=consent("changed"), error="refused", kind="source-incompatible")
        vault.submit("confirm-resume", scope=scope, grant=grant, capture_basis="edition-1",
                     compatibility=consent("compatible"), error="differs", kind="conflict")
        update(vault, scope, grant, 1, [change(missing, None)],
               error="refused", kind="source-incompatible")
        vault.submit("cancel", scope=scope, expected_epoch=2)

        grant = vault.submit("activate", **vault.activation(scope, epoch=2), progressive="resume")
        for _ in range(2):
            vault.submit("confirm-resume", scope=scope, grant=grant, capture_basis="edition-1",
                         compatibility=consent("compatible"))
        update(vault, scope, grant, 1, [change(missing, None), change(KEY, 1)],
               error="declaration differs", kind="conflict")
        vault.submit("check-component", scope=scope, grant=grant, key=missing,
                     error="not declared", kind="not-declared")
        assert vault.submit("check-component", scope=scope, grant=grant, key=KEY)["receipt"] == receipt

        vault.source.write_bytes(PAYLOAD[::-1])
        finished = checkpoint(vault, scope, grant, second, {"set": "second-page"})
        bad = dict(finished, descriptor={**finished["descriptor"], "size_bytes": 1})
        vault.submit("checkpoint", **bad, error="verified length", kind="conflict")
        saved = vault.submit("checkpoint", **finished)
        update(vault, scope, grant, 1, continuation={"set": "later"})
        assert vault.submit("checkpoint", **finished) == saved
        vault.submit("checkpoint", **dict(finished, continuation="clear"),
                     error="replay differs", kind="conflict")
        vault.submit("acquisition-state", scope=scope, grant=grant, stamp=snapshot["stamp"],
                     offset=1, error="snapshot changed", kind="conflict")
        position = update(vault, scope, grant, 2, [
            {"revise-size": {"asset": "book", "size": {"exact": 2 * len(PAYLOAD)}}},
            {"seal-asset": {"asset": "book", "coverage": "complete"}},
            {"seal-scope": "complete"},
        ])
        assert position == {"revision": 3, "capture_basis": "edition-1",
                            "continuation": "later", "coverage": "complete"}
        replay = update(vault, scope, grant, 0, declarations, basis="edition-1")
        assert replay["revision"] == 1 and replay["continuation"] is None
        update(vault, scope, grant, 3, [change(missing, None)], error="sealed", kind="settled")
        terminal = {"revision": 3, "outcome": "complete"}
        vault.submit("settle-acquisition", scope=scope, grant=grant,
                     terminal={**terminal, "revision": 2}, error="revision differs", kind="conflict")
        for _ in range(2):
            assert vault.submit("settle-acquisition", scope=scope, grant=grant, terminal=terminal) == terminal
    with vault.authority():
        facts = vault.submit("inspect", scope=scope)
        assert facts["accepted"] == 2 and facts["progressive_terminal"] == terminal
        assert facts["progressive_position"]["continuation"] is None
        assert vault.submit("receipt", scope=scope, key=second) == saved
        vault.submit("activate", **vault.activation(scope, epoch=3), progressive="resume",
                     error="settled", kind="settled")
    print("Progressive decisions: lost reply and process death, exact replay, Resume, and settlement")
    return scope, interrupted


def publication(vault, scope, interrupted):
    def published_files(pin):
        object_id, version = pin["object_id"], pin["version"]
        root = object_path(vault.root, object_id)
        head = json.loads((root / "inventory.json").read_bytes())["head"]
        inventory = physical(vault.root, object_id, head)
        return {
            name: object_path(vault.root, object_id) / inventory["manifest"][digest][0]
            for digest, names in inventory["versions"][version]["state"].items()
            for name in names
        }

    for boundary in ("transaction-asset-verified", "transaction-item-published",
                     "custody-release-authorized"):
        with vault.authority(pause=boundary) as leader:
            with vault.process("custody:request", encoded({"op": "publish", "scope": scope})) as caller:
                stopped(leader)
                reap(leader, signal.SIGKILL)
                assert caller.communicate(timeout=10)[0] == ""

    with vault.authority():
        result = vault.submit("publish", scope=scope)
        assert vault.submit("publish", scope=scope) == result
        assert result["status"] == "preserved"
        assert interrupted["item"]["version"] == "v1" and result["item"]["version"] == "v2"
        history = json.loads(published_files(interrupted["item"])["item.json"].read_bytes())
        historical = history["metadata"]["stashd.custody.capture"]
        assert historical["terminal"] is None and len(historical["components"]) == 1
        receipt = historical["components"][0]
        assert published_files(history["pins"][0])[receipt["file"]].read_bytes() == PAYLOAD
        state = published_files(result["item"])
        item = json.loads(state["item.json"].read_bytes())
        marker = item["metadata"]["stashd.custody.capture"]
        assert marker["scope"] == scope and marker["terminal"]["outcome"] == "complete"
        assert len(item["pins"]) == 1
        asset = item["pins"][0]
        state = published_files(asset)
        assert len(marker["components"]) == 2
        for component in marker["components"]:
            role = component["key"]["component"]
            expected = PAYLOAD if role == KEY["component"] else PAYLOAD[::-1]
            assert state[component["file"]].read_bytes() == expected
            assert component["sha512"] == sha512(expected)
            assert component["asset_id"] == asset["object_id"]
        assert not list((vault.journal / "prepared").iterdir())
    with vault.authority():
        assert vault.submit("publish", scope=scope) == result
    print("Compound publication: restarted across Asset, Item and release decisions; byte pins verified")


def partial(vault):
    scope = str(uuid4())
    missing = {"asset": "book", "component": "optional-note"}
    with vault.authority():
        grant = vault.submit("activate", **vault.activation(scope), progressive="new")
        update(vault, scope, grant, 0, [
            {"declare-asset": {"asset": "book", "size": {"exact": 2 * len(PAYLOAD)}}},
            change(KEY, len(PAYLOAD)), change(missing, len(PAYLOAD)),
            {"seal-asset": {"asset": "book", "coverage": "complete"}}, {"seal-scope": "complete"},
        ], basis="edition-1")
        receipt = vault.submit("checkpoint", **checkpoint(vault, scope, grant, KEY))
        # Finishing/preparing the second constituent does not make it coverage.
        checkpoint(vault, scope, grant, missing)
        for outcome in ("complete", {"indeterminate": {"message": "unknown", "evidence": []}}):
            vault.submit("settle-acquisition", scope=scope, grant=grant,
                         terminal={"revision": 1, "outcome": outcome},
                         error="contradicts accepted coverage", kind="conflict")
        terminal = {"revision": 1, "outcome": {"partial": [
            {"disposition": "retryable", "diagnostic": {"message": "Missing note", "evidence": []}}
        ]}}
        assert vault.submit("settle-acquisition", scope=scope, grant=grant, terminal=terminal) == terminal
        assert vault.submit("publish", scope=scope)["status"] == "partial"
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        assert vault.submit("receipt", scope=scope, key=missing) is None
        assert vault.submit("collect")["removed"] == 1
    print("A sealed partial settlement preserved only accepted components; staging did not count as coverage")


def upgrade(folder, previous, current):
    vault = Vault(folder, previous)
    early, parent, retry = (str(uuid4()) for _ in range(3))
    gap = {"asset": "book", "component": "metadata"}
    basis = "edition-1"
    asset = {"declare-asset": {"asset": "book", "size": {"estimated": 1024}}}
    seal = {"seal-asset": {"asset": "book", "coverage": "complete"}}
    close = [seal, {"seal-scope": "complete"}]
    declarations = [asset, change(KEY, len(PAYLOAD))]
    terminal = {"revision": 1, "outcome": {"partial": [
        {"disposition": "retryable", "diagnostic": {"message": "Missing metadata", "evidence": []}},
    ]}}
    with vault.authority():
        grant = vault.submit("activate", **vault.activation(early), progressive="new")
        vault.submit("import-discovery", scope=early, grant=grant, index=0,
                     observation={"basis": basis, "changes": declarations}, closed=False)
        early_receipt = vault.submit("checkpoint", **checkpoint(vault, early, grant, KEY))
        assert update(vault, early, grant, 1, [seal])["revision"] == 2

        grant = vault.submit("activate", **vault.activation(parent), progressive="new")
        update(vault, parent, grant, 0, [*declarations, change(gap, len(PAYLOAD)), *close], basis=basis)
        vault.submit("checkpoint", **checkpoint(vault, parent, grant, KEY))
        vault.submit("settle-acquisition", scope=parent, grant=grant, terminal=terminal)
        original = vault.submit("publish", scope=parent)["item"]
        grant = vault.submit("activate", **vault.activation(retry), progressive="retry-missing")
        vault.submit("seed-retry", scope=retry, grant=grant, parent=parent)
        old_receipt = vault.submit("checkpoint", **checkpoint(vault, retry, grant, gap))

    vault.binary = current
    with vault.authority():
        assert vault.submit("receipt", scope=early, key=KEY) == early_receipt
        grant = vault.submit("activate", **vault.activation(early, epoch=1), progressive="resume")
        page = vault.submit("acquisition-state", scope=early, grant=grant, stamp=None, offset=0)
        assert page["position"]["revision"] == 2 and page["entry"]["state"]["coverage"] == "complete"

        assert vault.submit("receipt", scope=retry, key=gap) == old_receipt
        grant = vault.submit("activate", **vault.activation(retry, epoch=1), progressive="resume")
        vault.submit("check-component", scope=retry, grant=grant, key=gap,
                     error="requires source compatibility confirmation", kind="resume-required")
        vault.submit("confirm-resume", scope=retry, grant=grant, capture_basis=basis, compatibility=consent("compatible"))
        assert vault.submit("check-component", scope=retry, grant=grant, key=gap)["receipt"] == old_receipt
        position = update(vault, retry, grant, 0, close)
        vault.submit("settle-acquisition", scope=retry, grant=grant,
                     terminal={"revision": position["revision"], "outcome": "complete"})
        published = vault.submit("publish", scope=retry)["item"]
        assert published == {**original, "version": "v2"}
        physical(vault.root, published["object_id"], "v2")
        item = object_path(vault.root, published["object_id"]) / "v2" / "content/item.json"
        record = json.loads(item.read_bytes())
        components = record["metadata"]["stashd.custody.capture"]["components"]
        assert {entry["key"]["component"] for entry in components} == {KEY["component"], gap["component"]}
        pin, = record["pins"]
        inventory = physical(vault.root, pin["object_id"], pin["version"])
        assert set(inventory["versions"][pin["version"]]["state"][sha512(PAYLOAD)]) == {
            entry["file"] for entry in components
        }
    print("Upgrade: older Discovery seal and pre-affirmation Retry Missing receipt survived; v2 pins verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("vault_parent", type=Path, help="Directory on supported local storage")
    parser.add_argument("--previous-core", type=Path, help="Optional 71ef6f0 proof binary for the journal-upgrade witness")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="progressive-custody-", dir=args.vault_parent) as root:
        vault = Vault(Path(root) / "vault", args.binary.resolve())
        if "STASHD_TEST_CUSTODY_LOOP" in vault.env:
            not_opted_in = vault.cli("custody:serve", "--proof", check=False,
                                     extra={"STASHD_TEST_CUSTODY_LOOP": "0"})
            assert not_opted_in.returncode != 0 and "Unsupported custody mount" in not_opted_in.stderr
            not_proof = vault.cli("custody:serve", check=False)
            assert not_proof.returncode != 0 and "Fault-injection builds cannot serve" in not_proof.stderr
            assert not vault.journal.exists()
        publication(vault, *acceptance(vault))
        partial(vault)
        if args.previous_core:
            upgrade(Path(root) / "upgrade", args.previous_core.resolve(strict=True), args.binary.resolve(strict=True))


if __name__ == "__main__":
    main()
