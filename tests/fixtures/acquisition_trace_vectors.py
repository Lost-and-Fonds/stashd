"""Translate canonical decision steps into the independent peer's RPC calls."""

import hashlib
import os


ASSET = "book"
BASIS = "vector-edition"


def segments(case):
    groups = [[]]
    for step in case["steps"]:
        if step[0] == "activate" and step[2] == "ok":
            groups.append([])
        else:
            groups[-1].append(step)
    return groups


def unsupported(case):
    if len(segments(case)) > 2:
        return "requires distinguishing multiple replacements with identical launch snapshots"
    if any(op == "lookup" and len(args) > 1 for op, args, _ in case["steps"]):
        return "RPC selects the namespace at invocation, not in lookup"
    return None


def fault(case):
    for index, (operation, _, _) in enumerate(case["steps"]):
        if operation == "cancel":
            accepted = any(op == "checkpoint" for op, _, _ in case["steps"][:index])
            return "acquisition-before-checkpoint-reply" if accepted else "acquisition-writer-finished"
        if operation == "checkpoint-lost":
            return "acquisition-before-checkpoint-reply"
        if operation == "confirm-lost":
            return "acquisition-before-confirmation-reply"
        if operation == "settle-lost":
            return "acquisition-progressive-settled"
    return None


def gap_parent(peer, request, gap, length):
    position = peer.update(request["position"], [
        peer.variant("declare-asset", {"asset-key": ASSET, "size": peer.variant("estimated", "8")}),
        peer.variant("declare-component", {"key": peer.key(ASSET, gap), "exact-bytes": str(length)}),
        peer.declare_component(ASSET, "prior", "text/plain", b"prior"),
    ], basis=BASIS)
    peer.capture_part((ASSET, "prior", "text/plain", b"prior"))
    position = peer.update(position, [peer.seal(ASSET), peer.variant("seal-scope", "complete")])
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": coverage(peer, "partial")}}


def coverage(peer, outcome):
    if outcome == "partial":
        return peer.variant(outcome, [{"disposition": "retryable", "diagnostic": peer.DIAGNOSTIC}])
    if outcome == "indeterminate":
        return peer.variant(outcome, peer.DIAGNOSTIC)
    return outcome


def continuation(peer, value):
    return "clear" if value is None else peer.variant("set", value)


def run(case, peer, request):
    steps = segments(case)
    position = request["position"]
    if steps[0][0][0] == "retry-missing" and request["intent"] == "new":
        return gap_parent(peer, request, *steps[0][0][1])
    active = steps[1] if request["intent"] == "resume" else steps[0]
    _, entries = peer.state()
    asset_exists = bool(entries)
    reservations = {}
    artifacts = {}
    writers = {}
    allowances = {}
    prefix = {}
    receipts = {
        entry["value"]["receipt"]["id"]: f"receipt-{index}"
        for index, entry in enumerate((entry for entry in entries if entry["tag"] == "component"
                                       and entry["value"]["receipt"] is not None), 1)
    }
    index = len(receipts)
    for op, args, expected in active:
        if op == "retry-missing":
            assert request["intent"] == op and position["capture-basis"] == BASIS
            assert [entry["value"]["expectation"]["key"] for entry in entries if entry["tag"] == "component"] == [
                peer.key(ASSET, args[0]),
            ]
            actual = "ok"
        elif op == "declare":
            name, size = args
            changes = [] if asset_exists else [peer.variant("declare-asset", {
                "asset-key": ASSET, "size": peer.variant("estimated", "8"),
            })]
            changes.append(peer.variant("declare-component", {
                "key": peer.key(ASSET, name), "exact-bytes": None if size is None else str(size),
            }))
            result = peer.change_result(position, changes, basis=None if asset_exists else BASIS)
            actual = result.get("error", "ok")
            if "ok" in result:
                position = result["ok"]
                asset_exists = True
        elif op == "reserve":
            name, allowance = args
            result = peer.callback(peer.INPUT + "reserve", key=peer.key(ASSET, name))
            if "error" in result:
                actual = result["error"]
            elif result["ok"]["tag"] == "reserved":
                granted = result["ok"]["value"]
                allowances[name] = int(granted["authorised-bytes"])
                assert allowances[name] >= allowance
                prefix[name] = allowances[name] - allowance
                reservations[name] = granted["reservation"]
                actual = "reserved"
            else:
                assert result["ok"]["tag"] == "already-accepted"
                actual = receipts[result["ok"]["value"]["id"]]
        elif op == "extend":
            name, increment, _capacity = args
            result = peer.callback(peer.RESERVATION + "extend", self=reservations[name],
                                   **{"additional-bytes": str(increment)})
            actual = result.get("error", "ok")
            if "ok" in result:
                allowances[name] += increment
                assert result["ok"] == str(allowances[name])
        elif op in ("write", "finish"):
            name, text = args
            if name not in writers:
                writers[name] = peer.callback(peer.RESERVATION + "open-writer", self=reservations[name],
                                              **{"media-type": "text/plain", "metadata": []})["ok"]
                if op == "write" and prefix[name]:
                    # Translate the canonical allowance to the host's chosen starting grant.
                    assert peer.callback(peer.WRITER + "write", self=writers[name],
                                         bytes=[0] * prefix[name]) == {"ok": None}
            writer = writers[name]
            if op == "write" or text:
                actual = peer.callback(peer.WRITER + "write", self=writer, bytes=list(text.encode())).get("error", "ok")
            else:
                actual = "ok"
            if op == "finish":
                if actual == "ok":
                    result = peer.callback(peer.WRITER + "finish", self=writer)
                    if "ok" in result:
                        artifacts[name] = result["ok"]
                        actual = "staged"
                    else:
                        actual = "writer-failed"
                else:
                    actual = "writer-failed"
                peer.drop(writer)
        elif op in ("checkpoint", "checkpoint-lost"):
            _, name, text, next_value = args
            if expected == "stale-authority":
                # The driver checks the stale grant; this peer cannot own the predecessor's handle.
                continue
            result = peer.callback(peer.RESERVATION + "checkpoint", self=reservations[name],
                                   artifact=artifacts[name], continuation=continuation(peer, next_value))
            if "error" in result:
                actual = result["error"]
            else:
                saved = result["ok"]
                if saved["id"] not in receipts:
                    index += 1
                    receipts[saved["id"]] = f"receipt-{index}"
                assert saved["sha512"] == hashlib.sha512(text.encode()).hexdigest()
                assert saved["key"] == peer.key(ASSET, name) and saved["size-bytes"] == str(len(text.encode()))
                actual = receipts[saved["id"]]
        elif op == "lookup":
            _, observed = peer.state()
            receipt = next(entry["value"]["receipt"] for entry in observed if entry["tag"] == "component"
                           and entry["value"]["expectation"]["key"] == peer.key(ASSET, args[0]))
            actual = "missing" if receipt is None else receipts[receipt["id"]]
        elif op in ("confirm", "confirm-lost"):
            basis = BASIS if len(args) == 1 else args[1]
            result = peer.callback(peer.INPUT + "confirm-resume", **{
                "capture-basis": basis, "compatibility": peer.variant(args[0], peer.DIAGNOSTIC),
            })
            actual = result.get("error", "ok")
        elif op in ("seal", "continuation"):
            value, = args
            changes = [] if op == "continuation" else [
                peer.variant("seal-asset", {"asset-key": ASSET, "coverage": coverage(peer, value)}),
                peer.variant("seal-scope", coverage(peer, value)),
            ]
            result = peer.change_result(position, changes, continuation=continuation(peer, value) if not changes else "keep")
            actual = result.get("error", "ok")
            if "ok" in result:
                position = result["ok"]
        elif op in ("settle", "settle-lost"):
            _, outcome, *revision = args
            # The driver observes the result at the Operations/Vault boundary.
            return {"ok": {"scope-revision": str(revision[0]) if revision else position["scope-revision"],
                           "outcome": coverage(peer, outcome)}}
        elif op == "interrupt":
            assert expected == "interrupted"
            os._exit(75)
        elif op == "cancel":
            raise AssertionError("Driver did not stop the invocation at the cancellation barrier")
        else:
            raise AssertionError(f"Unmapped canonical step: {op}")
        assert actual == expected, (case["name"], op, args, actual, expected)
    if len(steps) > 1 and request["intent"] != "resume":
        os._exit(75)
    current, entries = peer.state()
    final = case["final"]
    assert current["scope-revision"] == str(final["revision"]) and current["continuation"] == final["continuation"]
    assert sum(entry["value"]["receipt"] is not None for entry in entries if entry["tag"] == "component") == final["accepted"]
    return {"error": peer.variant("failed", {"message": "Trace intentionally left scope open", "retryable": False})}
