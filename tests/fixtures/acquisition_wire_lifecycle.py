"""Canonical acquisition wire cases that need a lifecycle or replacement."""

from copy import deepcopy
import os


CASES = {
    "resume-compatible": (10, 14),
    "resume-changed": (11,),
    "resume-unverifiable": (12,),
    "stale-grant": (13,),
    "complete": (15,),
    "partial": (16,),
    "indeterminate": (17,),
    "failure": (18,),
    "invalid-result": (19,),
}


def stage(peer, position, vectors, basis):
    sample = vectors["wire"][8]["result"]["ok"]
    slot = sample["key"]
    data = bytes(next(sample["params"]["bytes"] for sample in vectors["wire"]
                      if sample["method"] == peer.WRITER + "write"))
    position = peer.update(position, [
        peer.variant("declare-asset", {"asset-key": slot["asset-key"], "size": peer.variant("estimated", str(len(data)))}),
        peer.variant("declare-component", {"key": slot, "exact-bytes": sample["size-bytes"]}),
    ], basis=basis)
    return position, (slot["asset-key"], slot["component-key"], "text/plain", data)


def exercise_resume(peer, request, vectors, samples):
    position = request["position"]
    confirmation = samples[0]
    if request["intent"] == "new":
        _, part = stage(peer, position, vectors, confirmation["params"]["capture-basis"])
        peer.capture_part(part, continuation=vectors["wire"][8]["params"]["continuation"])
        os._exit(75)
    assert request["intent"] == "resume" and position["capture-basis"] == confirmation["params"]["capture-basis"]
    assert peer.callback(confirmation["method"], **confirmation["params"]) == confirmation["result"]
    if "error" in confirmation["result"]:
        return {"error": peer.variant("invalid-data", {"message": "Canonical source rejection", "retryable": False})}
    reserve = samples[1]
    expected = deepcopy(reserve["result"])
    _, entries = peer.state()
    saved, = [entry["value"]["receipt"] for entry in entries if entry["tag"] == "component"]
    for field in ("id", "asset-id"):
        expected["ok"]["value"][field] = saved[field]
    assert peer.callback(reserve["method"], **reserve["params"]) == expected
    asset = reserve["params"]["key"]["asset-key"]
    position = peer.update(position, [peer.seal(asset), peer.variant("seal-scope", "complete")])
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}


def run(case, vectors, peer, request):
    samples = [vectors["wire"][index] for index in CASES[case]]
    if case.startswith("resume-"):
        return exercise_resume(peer, request, vectors, samples)
    sample, = samples
    result = sample["result"]
    if case == "stale-grant":
        stage(peer, request["position"], vectors, "wire-stale")
        assert peer.callback(sample["method"], **sample["params"]) == result
        return {"error": peer.variant("failed", {"message": "Canonical stale authority", "retryable": False})}
    if "error" in result or not sample.get("valid", True):
        return result
    coverage = result["ok"]["outcome"]
    position, part = stage(peer, request["position"], vectors, "wire-terminal")
    if case != "partial":
        peer.capture_part(part)
    position = peer.update(position, [], continuation=peer.variant("set", "before-seal"))
    seal = coverage if case == "indeterminate" else "complete"
    position = peer.update(position, [
        peer.variant("seal-asset", {"asset-key": part[0], "coverage": seal}),
        peer.variant("seal-scope", seal),
    ], continuation="clear")
    assert position["scope-revision"] == result["ok"]["scope-revision"]
    return result
