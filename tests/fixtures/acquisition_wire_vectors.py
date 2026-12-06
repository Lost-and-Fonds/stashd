"""Run the canonical callback examples, binding only host-issued values."""

from copy import deepcopy


CASES = {"discovery-batch": (0,), "round-trip": tuple(range(1, 10)), "invalid-extend": (20,)}


def discover(case, vectors, peer, request, source):
    if case != "discovery-batch":
        return None
    sample = vectors["wire"][0]
    item, = sample["params"]["batch"]["expectations"]
    batches = [
        {"items": [{"id": item["item-id"], "reference": f"{source}/0", "source": None,
                    "size-bytes": None, "size-estimated": False, "metadata": []}],
         "expectations": [], "progress": peer.variant("more", {"value": "first-item"})},
        sample["params"]["batch"],
        {"items": [], "expectations": [], "progress": peer.variant("finished", peer.variant("exhaustive", None))},
    ]
    for batch in batches:
        assert peer.callback(sample["method"], batch=batch) == sample["result"]
    return {"ok": None}


def run(case, vectors, peer, request):
    samples = vectors["wire"]
    position = request["position"]
    if case == "discovery-batch":
        observation, = samples[0]["params"]["batch"]["expectations"]
        asset = observation["changes"][0]["value"]["asset-key"]
        _, entries = peer.state()
        entry, = entries
        assert position["capture-basis"] == observation["capture-basis"]
        assert entry["value"]["expectation"] == observation["changes"][0]["value"]
        position = peer.update(position, [peer.seal(asset), peer.variant("seal-scope", "complete")])
        return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}

    declaration, sealing, reserve, extend, open_writer, write, finish, checkpoint, state = samples[1:10]
    asset_entry, = state["result"]["ok"]["entries"]
    expected_position = declaration["result"]["ok"]
    position = peer.update(position, [peer.variant("declare-asset", asset_entry["value"]["expectation"])],
                           basis=expected_position["capture-basis"])
    assert position["scope-revision"] == declaration["params"]["update"]["base-revision"]
    assert peer.callback(declaration["method"], **declaration["params"]) == declaration["result"]

    result = peer.callback(reserve["method"], **reserve["params"])
    expected = deepcopy(reserve["result"])
    granted = result["ok"]["value"]
    reservation = granted["reservation"]
    expected["ok"]["value"]["reservation"]["$resource"]["id"] = reservation["$resource"]["id"]
    expected["ok"]["value"]["authorised-bytes"] = granted["authorised-bytes"]
    assert result == expected and int(granted["authorised-bytes"]) > 0
    if case == "invalid-extend":
        invalid, = [samples[index] for index in CASES[case]]
        peer.callback(invalid["method"], **{**invalid["params"], "self": reservation})
        raise AssertionError("Numeric u64 crossed the public callback boundary")

    assert case == "round-trip"
    increment = extend["params"]["additional-bytes"]
    assert int(extend["result"]["ok"]) - int(reserve["result"]["ok"]["value"]["authorised-bytes"]) == int(increment)
    assert peer.callback(extend["method"], self=reservation, **{"additional-bytes": increment}) == {
        "ok": str(int(granted["authorised-bytes"]) + int(increment)),
    }
    writer = peer.callback(open_writer["method"], **{**open_writer["params"], "self": reservation})["ok"]
    expected = deepcopy(open_writer["result"]["ok"])
    expected["$resource"]["id"] = writer["$resource"]["id"]
    assert writer == expected
    assert peer.callback(write["method"], **{**write["params"], "self": writer}) == write["result"]
    artifact = peer.callback(finish["method"], self=writer)["ok"]
    expected = {**finish["result"]["ok"], "reference": artifact["reference"]}
    assert artifact == expected
    peer.drop(writer)
    receipt = peer.callback(checkpoint["method"], **{
        **checkpoint["params"], "self": reservation, "artifact": artifact,
    })["ok"]
    expected = {**checkpoint["result"]["ok"], "id": receipt["id"], "asset-id": receipt["asset-id"]}
    assert receipt == expected and receipt["id"] and receipt["asset-id"]
    page = peer.callback(state["method"], **state["params"])
    expected = deepcopy(state["result"])
    cursor = page["ok"]["next"]
    assert isinstance(cursor, str) and cursor
    expected["ok"]["next"] = cursor
    assert page == expected
    assert peer.callback(sealing["method"], **sealing["params"]) == sealing["result"]
    position = sealing["result"]["ok"]
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": position["coverage"]}}
