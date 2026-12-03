#!/usr/bin/python3
"""Independent Plugin API v0.20 peer for a small digitised field notebook."""

import json
import os
import sys


PREFIX = "stashd:plugin/"
INPUT = "input-host."
RESERVATION = INPUT + "acquisition-reservation."
WRITER = "io-host.staged-writer."
DIAGNOSTIC = {"message": "The notebook edition is still pinned", "evidence": []}
PARTS = (
    ("notebook", "primary", "text/plain", b"Field notebook: river survey\n"),
    ("notebook", "metadata", "application/json", b'{"location":"river","survey":12}\n'),
    ("supporting", "index", "text/csv", b"page,topic\n1,river\n"),
)


def variant(tag, value):
    return {"tag": tag, "value": value}


def read():
    size = int.from_bytes(sys.stdin.buffer.read(4), "big")
    return json.loads(sys.stdin.buffer.read(size))


def send(frame):
    data = json.dumps({"protocol": 1, **frame}, separators=(",", ":")).encode()
    sys.stdout.buffer.write(len(data).to_bytes(4, "big") + data)
    sys.stdout.buffer.flush()


def callback(method, **params):
    global request_id
    request_id += 1
    key = f"call-{request_id}"
    send({"kind": "request", "id": key, "invocation": invocation,
          "method": PREFIX + method, "params": params})
    reply = read()
    assert reply["invocation"] == invocation and reply["id"] == key
    return reply["result"]


def drop(resource):
    assert callback("rpc.resource-drop", resource=resource) is None


def key(asset, component):
    return {"asset-key": asset, "component-key": component}


def declare_component(asset, name, _, data):
    return variant("declare-component", {"key": key(asset, name),
                                          "exact-bytes": None if name == "metadata" else str(len(data))})


def update(position, changes, *, basis=None, continuation="keep"):
    return callback(INPUT + "update-expectations", update={
        "base-revision": position["scope-revision"], "capture-basis": basis,
        "changes": changes, "continuation": continuation,
    })["ok"]


def acquire(item, request):
    mode, _, _, item_number = item["reference"].split("/")
    position = request["position"]
    basis = "notebook-edition-3/" + item_number
    parts = PARTS if int(item_number) % 2 == 0 else PARTS[:2]
    accepted = set()
    if request["intent"] == "resume":
        assert position["capture-basis"] == basis
        cursor = None
        while True:
            page = callback(INPUT + "acquisition-state", cursor=cursor, maximum=1)["ok"]
            assert page["position"] == position
            for entry in page["entries"]:
                if entry["tag"] == "component" and entry["value"]["receipt"] is not None:
                    accepted.add(entry["value"]["expectation"]["key"]["component-key"])
            cursor = page["next"]
            if cursor is None:
                break
        assert accepted in (set(), {"primary"}), accepted
        assert position["continuation"] == ("metadata" if accepted else None)
        if mode in ("interrupt", "incompatible"):
            assert accepted == {"primary"}
        assert callback(INPUT + "reserve", key=key("notebook", "primary")) == {"error": "resume-required"}
        compatibility = "changed" if mode == "incompatible" else "compatible"
        decision = callback(INPUT + "confirm-resume", **{
            "capture-basis": basis, "compatibility": variant(compatibility, DIAGNOSTIC),
        })
        if mode == "incompatible":
            assert decision == {"error": "source-incompatible"}
            assert callback(INPUT + "reserve", key=key("notebook", "metadata")) == {"error": "source-incompatible"}
            return {"error": variant("invalid-data", {"message": "Changed edition", "retryable": False})}
        assert decision == {"ok": None}
        if accepted:
            check = callback(INPUT + "reserve", key=key("notebook", "primary"))["ok"]
            assert check["tag"] == "already-accepted"
    else:
        assert request["intent"] == "new"
        declarations = [
            variant("declare-asset", {"asset-key": "notebook", "size": variant("estimated", "80")}),
            declare_component(*parts[0]),
            declare_component(*parts[1]),
        ]
        position = update(position, declarations, basis=basis)
        assert update(request["position"], declarations, basis=basis) == position

    seals = []
    for asset, name, media, data in parts:
        if name in accepted:
            continue
        if asset == "supporting":
            position = update(position, [
                variant("declare-asset", {"asset-key": asset, "size": variant("unknown", {
                    "message": "Index exports do not report a length", "evidence": [],
                })}),
                declare_component(asset, name, media, data),
            ])
            seals.append(variant("seal-asset", {"asset-key": asset, "coverage": "complete"}))
        slot = key(asset, name)
        reserved = callback(INPUT + "reserve", key=slot)["ok"]["value"]
        reservation = reserved["reservation"]
        assert callback(INPUT + "reserve", key=slot) == {"error": "busy"}
        assert callback(RESERVATION + "extend", self=reservation,
                        **{"additional-bytes": str(1 << 30)}) == {"error": "capacity"}
        assert int(callback(RESERVATION + "extend", self=reservation,
                            **{"additional-bytes": "1"})["ok"]) == int(reserved["authorised-bytes"]) + 1
        writer = callback(RESERVATION + "open-writer", self=reservation, **{
            "media-type": media, "metadata": [{"schema": "fixture:role", "json": json.dumps({"role": name})}],
        })["ok"]
        assert callback(WRITER + "write", self=writer, bytes=list(data)) == {"ok": None}
        artifact = callback(WRITER + "finish", self=writer)["ok"]
        drop(writer)
        continuation = variant("set", "metadata") if name == "primary" else "keep"
        receipt = callback(RESERVATION + "checkpoint", self=reservation,
                           artifact=artifact, continuation=continuation)["ok"]
        assert receipt["key"] == slot and receipt["size-bytes"] == str(len(data))
        if name == "primary" and request["intent"] == "new" and mode in ("interrupt", "incompatible"):
            os._exit(33)
        assert callback(RESERVATION + "checkpoint", self=reservation,
                        artifact=artifact, continuation=continuation)["ok"] == receipt
        drop(reservation)
    position = update(position, [
        variant("revise-size", {"asset-key": "notebook", "size": variant("exact", str(sum(
            len(data) for asset, _, _, data in parts if asset == "notebook"
        )))}),
        variant("seal-asset", {"asset-key": "notebook", "coverage": "complete"}),
        *seals, variant("seal-scope", "complete"),
    ], continuation="clear")
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}


send({"kind": "request", "id": "hello", "method": "hello",
      "params": {"min": 1, "max": 1, "max-frame-bytes": 1024 * 1024}})
assert read()["result"]["protocol"] == 1
call = read()
invocation = call["invocation"]
request_id = 0
params = call["params"]
operation = call["method"].split(".")[-1]
if operation == "can-resolve":
    result = params["source"]["reference"].startswith("fixture:v020:")
elif operation == "resolve":
    source = params["source"]["reference"].split(":")[-1]
    result = {"ok": {"id": source, "canonical-reference": source,
                     "estimated-item-count": int(source.split("/")[-1]),
                     "size-bytes": None, "size-estimated": False, "metadata": []}}
elif operation == "discover":
    request = params["request"]
    assert request["maximum-expectation-changes-per-batch"] > 0
    source = request["input-id"]
    count = int(source.split("/")[-1])
    maximum = request["maximum-items-per-batch"]
    for start in range(0, count, maximum):
        end = min(start + maximum, count)
        assert callback(INPUT + "commit-discovery-batch", batch={
            "items": [
                {"id": str(n), "reference": f"{source}/{n}", "source": None,
                 "size-bytes": None, "size-estimated": False, "metadata": []}
                for n in range(start, end)
            ],
            "expectations": [],
            "progress": variant("finished", variant("exhaustive", None)) if end == count
            else variant("more", {"value": str(end)}),
        }) == {"ok": None}
    result = {"ok": None}
elif operation == "acquire":
    result = acquire(params["item"], params["request"])
else:
    raise AssertionError(operation)
send({"kind": "response", "id": call["id"], "invocation": invocation, "result": result})
