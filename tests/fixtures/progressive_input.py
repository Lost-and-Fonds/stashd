#!/usr/bin/python3
"""Independent Plugin API v0.20 peer for a small digitised field notebook."""

import json
from copy import deepcopy
import os
from pathlib import Path
import sys
import time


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


def diagnostic_coverage(shape):
    message = "Notebook catalogue boundary is unknown"
    evidence = [{"schema": "fixture:coverage", "json": '{ "catalogue": "unbounded" }'}]
    value = [message, evidence] if shape == "array" else {"message": message, "evidence": evidence}
    return variant("indeterminate", value)


def read():
    size = int.from_bytes(sys.stdin.buffer.read(4), "big")
    assert 0 < size <= receive_limit, size
    payload = sys.stdin.buffer.read(size)
    assert len(payload) == size
    return json.loads(payload)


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


def stage_temporary():
    area = callback("io-host.open-staging-area")
    writer = callback("io-host.staging-area.create", self=area, **{"media-type": None, "metadata": []})["ok"]
    assert callback(WRITER + "write", self=writer, bytes=[0, 255]) == {"ok": None}
    artifact = callback(WRITER + "finish", self=writer)["ok"]
    drop(writer)
    stream = callback("io-host.open-staged-artifact", artifact=artifact, offset="1", length=None)["ok"]
    assert callback("io-host.byte-stream.read", self=stream) == {"ok": [255]}


def key(asset, component):
    return {"asset-key": asset, "component-key": component}


def declare_component(asset, name, _, data):
    return variant("declare-component", {"key": key(asset, name),
                                          "exact-bytes": None if name == "metadata" else str(len(data))})


def update(position, changes, *, basis=None, continuation="keep"):
    return change_result(position, changes, basis=basis, continuation=continuation)["ok"]


def change_result(position, changes, *, basis=None, continuation="keep"):
    return callback(INPUT + "update-expectations", update={
        "base-revision": position["scope-revision"], "capture-basis": basis,
        "changes": changes, "continuation": continuation,
    })


def capture_part(part, *, continuation="keep"):
    asset, name, media, data = part
    slot = key(asset, name)
    reserved = callback(INPUT + "reserve", key=slot)["ok"]["value"]
    reservation = reserved["reservation"]
    writer = callback(RESERVATION + "open-writer", self=reservation, **{
        "media-type": media, "metadata": [{"schema": "fixture:role", "json": json.dumps({"role": name})}],
    })["ok"]
    assert callback(WRITER + "write", self=writer, bytes=list(data)) == {"ok": None}
    artifact = callback(WRITER + "finish", self=writer)["ok"]
    drop(writer)
    receipt = callback(RESERVATION + "checkpoint", self=reservation,
                       artifact=artifact, continuation=continuation)["ok"]
    drop(reservation)
    return receipt


def seal(asset):
    return variant("seal-asset", {"asset-key": asset, "coverage": "complete"})


def state():
    cursor = None
    entries = []
    while True:
        result = callback(INPUT + "acquisition-state", cursor=cursor, maximum=1)
        if result.get("error") == "conflict":
            cursor = None
            entries.clear()
            continue
        page = result["ok"]
        entries.extend(page["entries"])
        cursor = page["next"]
        if cursor is None:
            return page["position"], entries


def overlap_acquire(request):
    position = request["position"]
    assert position["capture-basis"] == "overlapping-edition", position
    capture_part(PARTS[0])
    assert change_result(position, [seal("notebook")]) == {"error": "conflict"}
    observed, _ = state()
    assert observed == position, observed
    changes = [seal("notebook"), variant("seal-scope", "complete")]
    assert change_result(position, changes) == {"error": "conflict"}
    for _ in range(100):
        position, entries = state()
        if any(entry["tag"] == "component" and entry["value"]["expectation"]["key"]["component-key"] == "metadata"
               for entry in entries):
            break
        time.sleep(0.05)
    else:
        raise AssertionError("Late component was not imported")
    capture_part(PARTS[1])
    for _ in range(100):
        position, _ = state()
        if position["coverage"] == "complete":
            break
        assert change_result(position, changes) == {"error": "conflict"}
        time.sleep(0.05)
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}


def overlap_discovery(request):
    def batch(items, changes, progress, *, item="0"):
        return callback(INPUT + "commit-discovery-batch", batch={
            "items": items, "expectations": [{"item-id": item, "capture-basis": "overlapping-edition", "changes": changes}],
            "progress": progress,
        })
    primary = [
        variant("declare-asset", {"asset-key": "notebook", "size": variant("estimated", "80")}),
        declare_component(*PARTS[0]),
    ]
    item = {"id": "0", "reference": "overlap/batch/1/0", "source": None, "size-bytes": None,
            "size-estimated": False, "metadata": []}
    if request["continuation"] is None:
        assert batch([item], primary, variant("more", {"value": "primary"})) == {"ok": None}
    else:
        assert request["continuation"]["value"] == "primary"
    time.sleep(4)
    late = declare_component(*PARTS[1])
    assert batch([], [late], variant("more", {"value": "uncommitted"}), item="never-discovered") == {"error": "rejected"}
    assert batch([], [late], variant("more", {"value": "with-metadata"})) == {"ok": None}
    time.sleep(2)
    assert batch([], [seal("notebook"), variant("seal-scope", "complete")],
                 variant("more", {"value": "item-closed"})) == {"ok": None}
    time.sleep(2)
    assert callback(INPUT + "commit-discovery-batch", batch={
        "items": [], "expectations": [], "progress": variant("finished", variant("exhaustive", None)),
    }) == {"ok": None}
    return {"ok": None}


def retry_acquire(request, mode):
    position = request["position"]
    basis = "applicable-partial-edition"
    intent = request["intent"]
    if intent in ("retry-missing", "resume"):
        assert position["capture-basis"] == basis
        observed, entries = state()
        assert observed == position
        assert [entry["value"]["expectation"]["key"] for entry in entries if entry["tag"] == "component"] == [key("notebook", "metadata")]
        stage_temporary()
        slot = key("notebook", "metadata")
        assert callback(INPUT + "reserve", key=slot) == {"error": "resume-required"}
        unissued = {"$resource": {"type": PREFIX + "input-host.acquisition-reservation", "id": "unissued"}}
        assert callback(RESERVATION + "checkpoint", self=unissued, continuation="keep", artifact={
            "reference": "unstaged", "media-type": None, "size-bytes": "0", "metadata": [],
        }) == {"error": "resume-required"}
        assert change_result(position, [], basis=basis) == {"error": "resume-required"}
        assert change_result(position, [], continuation=variant("set", "too-soon")) == {"error": "resume-required"}
        assert state() == (position, entries)
        if mode == "unconfirmed":
            return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}
        compatibility = variant({"incompatible": "changed", "unverifiable": "unverifiable"}.get(mode, "compatible"),
                                DIAGNOSTIC)
        if mode != "confirmation":
            assert callback(INPUT + "confirm-resume", **{
                "capture-basis": "drifted-edition", "compatibility": compatibility,
            }) == {"error": "conflict"}
            assert callback(INPUT + "reserve", key=slot) == {"error": "resume-required"}
        confirmation = {"capture-basis": basis, "compatibility": compatibility}
        expected = {"ok": None} if compatibility["tag"] == "compatible" else {"error": "source-incompatible"}
        assert callback(INPUT + "confirm-resume", **confirmation) == expected
        assert callback(INPUT + "confirm-resume", **confirmation) == expected
        assert callback(INPUT + "confirm-resume", **{
            "capture-basis": basis, "compatibility": variant(compatibility["tag"], {
                **DIAGNOSTIC, "message": "A different diagnostic",
            }),
        }) == {"error": "conflict"}
        assert state() == (position, entries)
        if compatibility["tag"] != "compatible":
            assert callback(INPUT + "reserve", key=slot) == expected
            assert change_result(position, [seal("notebook")]) == expected
            return {"error": variant("invalid-data", {"message": "Retry Missing could not affirm the edition", "retryable": False})}
        assert callback(INPUT + "reserve", key=key("notebook", "primary")) == {"error": "not-declared"}
        if any(entry["value"]["receipt"] is not None for entry in entries if entry["tag"] == "component"):
            assert callback(INPUT + "reserve", key=key("notebook", "metadata"))["ok"]["tag"] == "already-accepted"
        else:
            capture_part(PARTS[1])
        outcome = "complete"
    else:
        assert request["intent"] == "new"
        position = update(position, [
            variant("declare-asset", {"asset-key": "notebook", "size": variant("exact", str(len(PARTS[0][3]) + len(PARTS[1][3])))}),
            declare_component(*PARTS[0]), declare_component(*PARTS[1]),
        ], basis=basis)
        capture_part(PARTS[0])
        outcome = variant("partial", [{"disposition": "retryable", "diagnostic": DIAGNOSTIC}])
    position = update(position, [seal("notebook"), variant("seal-scope", "complete")])
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": outcome}}


def streaming_acquire(request, mode, length):
    asset = "recording"
    slot = key(asset, "content")
    if request["intent"] == "resume":
        assert request["position"]["capture-basis"] == "streamed-fixture"
        assert callback(INPUT + "confirm-resume", **{
            "capture-basis": "streamed-fixture", "compatibility": variant("compatible", DIAGNOSTIC),
        }) == {"ok": None}
        if mode == "helper-resume":
            receipt = callback(INPUT + "reserve", key=slot)["ok"]
            assert receipt["tag"] == "already-accepted" and receipt["value"]["size-bytes"] == str(length)
            position = update(request["position"], [seal(asset), variant("seal-scope", "complete")])
            return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}
    position = update(request["position"], [
        variant("declare-asset", {"asset-key": asset, "size": variant("exact", str(length))}),
        variant("declare-component", {"key": slot, "exact-bytes": None}),
    ], basis="streamed-fixture")
    if mode.startswith("helper"):
        reservation = callback(INPUT + "reserve", key=slot)["ok"]["value"]["reservation"]
        writer = callback(RESERVATION + "open-writer", self=reservation, **{"media-type": None, "metadata": []})["ok"]
        helper = callback("io-host.start-helper", name="timeout", args=["30", "sleep", "30"],
                          input=None, output=writer, credentials=[])["ok"]
        assert callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 20})["state"] == "pending"
        assert callback("io-host.helper-process.cancel", self=helper) is None
        while (event := callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 1000})["state"]) == "pending":
            pass
        assert event == variant("event", variant("terminal", "cancelled"))
        assert callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 0})["state"] == "end"
        drop(helper)
        drop(reservation)
    reserved = callback(INPUT + "reserve", key=slot)["ok"]["value"]
    reservation = reserved["reservation"]
    initial = int(reserved["authorised-bytes"])
    assert callback(RESERVATION + "extend", self=reservation,
                    **{"additional-bytes": str(1 << 40)}) == {"error": "capacity"}
    if length > initial:
        assert callback(RESERVATION + "extend", self=reservation,
                        **{"additional-bytes": str(length - initial)}) == {"ok": str(length)}
    writer = callback(RESERVATION + "open-writer", self=reservation,
                      **{"media-type": "application/octet-stream", "metadata": []})["ok"]
    if mode.startswith("helper"):
        helper = callback("io-host.start-helper", name="head", args=["-c", str(length), "/dev/zero"],
                          input=None, output=writer, credentials=[])["ok"]
        observed = 0
        while True:
            poll = callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 1000})
            assert not poll["invocation-cancel-requested"]
            if poll["state"] == "pending":
                continue
            event = poll["state"]["value"]
            if event["tag"] == "terminal":
                terminal = event["value"]
                assert terminal["tag"] == "exited" and terminal["value"]["code"] == 0, terminal
                assert terminal["value"]["output"] == writer
                writer = terminal["value"]["output"]
                assert observed == length
                break
            assert event["tag"] == "stdout-activity", event
            count = int(event["value"])
            assert observed < count <= length
            observed = count
        drop(helper)
    else:
        chunk = [0] * 196608
        for offset in range(0, length, len(chunk)):
            assert callback(WRITER + "write", self=writer, bytes=chunk[:length-offset]) == {"ok": None}
    artifact = callback(WRITER + "finish", self=writer)["ok"]
    assert artifact["size-bytes"] == str(length)
    drop(writer)
    receipt = callback(RESERVATION + "checkpoint", self=reservation, artifact=artifact, continuation="keep")["ok"]
    assert receipt["size-bytes"] == str(length)
    drop(reservation)
    if mode == "helper-resume":
        os._exit(75)
    position = update(position, [seal(asset), variant("seal-scope", "complete")])
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}


def helper_events():
    def begin(name, *args):
        return callback("io-host.start-helper", name=name, args=args, input=None, output=None, credentials=[])

    assert begin("false") == {"error": "denied"}
    for name, args, channel, expected, code in [
        ("printf", (r"\377\rraw",), "stdout", b"\xff\rraw", 0),
        ("head", ("-c", "400000", "/dev/zero"), "stdout", bytes(400000), 0),
        ("cat", ("/missing-input",), "stderr", None, 1),
    ]:
        helper = begin(name, *args)["ok"]
        captured = bytearray()
        chunks = 0
        while True:
            poll = callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 1000})
            assert not poll["invocation-cancel-requested"]
            if poll["state"] == "pending":
                continue
            event = poll["state"]["value"]
            if event["tag"] == "terminal":
                assert event["value"] == variant("exited", {"code": code, "output": None})
                break
            assert event["tag"] == "output" and event["value"]["channel"] == channel
            assert event["value"]["bytes"]
            captured.extend(event["value"]["bytes"])
            chunks += 1
        if expected is None:
            assert b"/missing-input" in captured
        else:
            assert captured == expected
            if len(expected) > 100000:
                assert chunks >= 2
        assert callback("io-host.helper-process.cancel", self=helper) is None
        assert callback("io-host.helper-process.next-event", self=helper, **{"wait-ms": 0})["state"] == "end"
        drop(helper)


def acquire(item, request):
    mode, argument, _, item_number = item["reference"].split("/")
    if mode in ("diagnostic-discovery", "diagnostic-update"):
        position = request["position"]
        if mode == "diagnostic-update":
            position = update(position, [variant("seal-scope", diagnostic_coverage(argument))],
                              continuation=variant("set", "diagnostic-checkpoint"))
            assert position["continuation"] == "diagnostic-checkpoint"
        assert position["coverage"] == diagnostic_coverage("object")
        return {"ok": {"scope-revision": position["scope-revision"], "outcome": position["coverage"]}}
    if mode == "vector-legacy":
        vectors = vector_data("input-acquisition")
        sample = {
            "legacy-rejects-modern": "modern-success",
            "modern-rejects-legacy": "legacy-success",
        }.get(argument, argument)
        result = deepcopy(vectors["legacy"][sample])
        data = bytes(next(sample["params"]["bytes"] for sample in vectors["wire"]
                          if sample["method"] == WRITER + "write"))
        if sample == "legacy-success":
            area = callback("io-host.open-staging-area")
            writer = callback("io-host.staging-area.create", self=area, **{"media-type": None, "metadata": []})["ok"]
            assert callback(WRITER + "write", self=writer, bytes=list(data)) == {"ok": None}
            artifact = callback(WRITER + "finish", self=writer)["ok"]
            expected, = result["ok"]["artifacts"]
            expected["reference"] = artifact["reference"]
            assert artifact == expected
        elif argument == "modern-success":
            assert argument == "modern-success"
            part = ("book", "page-1", "text/plain", data)
            position = update(request["position"], [
                variant("declare-asset", {"asset-key": part[0], "size": variant("exact", str(len(data)))}),
                declare_component(*part),
            ], basis="legacy-vector")
            capture_part(part)
            position = update(position, [], continuation=variant("set", "staged"))
            position = update(position, [seal(part[0]), variant("seal-scope", "complete")], continuation="clear")
            assert result["ok"]["scope-revision"] == position["scope-revision"]
        return result
    if mode in ("vector-trace", "vector-wire", "vector-lifecycle", "vector-helper", "vector-ownership"):
        peer = sys.modules[__name__]
        family = "helper-process" if mode in ("vector-helper", "vector-ownership") else "input-acquisition"
        vectors = vector_data(family)
        if mode == "vector-trace":
            from acquisition_trace_vectors import run
            return run(vectors["traces"][int(argument)], peer, request)
        if mode == "vector-wire":
            from acquisition_wire_vectors import run
            return run(argument, vectors, peer, request)
        if mode == "vector-lifecycle":
            from acquisition_wire_lifecycle import run
            return run(argument, vectors, peer, request)
        if mode == "vector-ownership":
            from helper_ownership_vectors import run
            return run(argument, vectors, peer)
        from helper_vectors import run
        return run(argument, vectors, peer, request)
    if mode == "uncertain":
        outcome = variant("indeterminate", {
            "message": "Notebook catalogue boundary is unknown",
            "evidence": [{"schema": "fixture:coverage", "json": '{ "catalogue": "unbounded" }'}],
        })
        position = update(request["position"], [variant("seal-scope", outcome)])
        return {"ok": {"scope-revision": position["scope-revision"], "outcome": outcome}}
    if mode == "overlap":
        return overlap_acquire(request)
    if mode == "retry":
        return retry_acquire(request, argument)
    if mode == "events":
        helper_events()
        return streaming_acquire(request, "stream", int(argument))
    if mode in ("stream", "helper", "helper-resume"):
        return streaming_acquire(request, mode, int(argument))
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
                        **{"additional-bytes": str(1 << 40)}) == {"error": "capacity"}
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
        if name == "primary" and request["intent"] == "new" and mode == "hold":
            # Let an operator stop the scope after one durable component.
            time.sleep(12)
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


def vector_data(family):
    return json.loads(Path(__file__).with_name(f"{family}-vectors.json").read_bytes())


scenario_file = Path(__file__).with_name("vector-scenario.json")
receive_limit = json.loads(scenario_file.read_bytes())["receive-limit"] if scenario_file.is_file() else 1024 * 1024
send({"kind": "request", "id": "hello", "method": "hello",
      "params": {"min": 1, "max": 1, "max-frame-bytes": receive_limit}})
hello = read()["result"]
assert hello["protocol"] == 1
call = read()
invocation = call["invocation"]
request_id = 0
params = call["params"]
operation = call["method"].split(".")[-1]
if operation == "can-resolve":
    result = params["source"]["reference"].startswith("fixture:v020:")
elif operation == "resolve":
    source = params["source"]["reference"].split(":")[-1]
    if source.startswith("uncertain/"):
        stage_temporary()
    result = {"ok": {"id": source, "canonical-reference": source,
                     "estimated-item-count": int(source.split("/")[-1]),
                     "size-bytes": None, "size-estimated": False, "metadata": []}}
elif operation == "discover":
    request = params["request"]
    source = request["input-id"]
    legacy = source.startswith(("vector-legacy/legacy-success/", "vector-legacy/legacy-rejects-modern/"))
    if not legacy:
        assert request["maximum-expectation-changes-per-batch"] > 0
    if source.startswith("uncertain/"):
        stage_temporary()
    count = int(source.split("/")[-1])
    maximum = request["maximum-items-per-batch"]
    if source.startswith("vector-wire/"):
        from acquisition_wire_vectors import discover
        result = discover(source.split("/")[1], vector_data("input-acquisition"), sys.modules[__name__], request, source)
    else:
        result = None
    for start in range(0, count if not source.startswith("overlap/") and result is None else 0, maximum):
        end = min(start + maximum, count)
        batch = {
            "items": [
                {"id": str(n), "reference": f"{source}/{n}", "source": None,
                 "size-bytes": None, "size-estimated": False, "metadata": []}
                for n in range(start, end)
            ],
            "progress": variant("finished", variant("exhaustive", None)) if end == count
            else variant("more", {"value": str(end)}),
        }
        if not legacy:
            batch["expectations"] = []
        if source.startswith("diagnostic-discovery/"):
            assert start == 0 and end == 1
            batch["expectations"] = [{
                "item-id": "0",
                "capture-basis": "diagnostic-fixture",
                "changes": [variant("seal-scope", diagnostic_coverage(source.split("/")[1]))],
            }]
        assert callback(INPUT + "commit-discovery-batch", batch=batch) == {"ok": None}
    result = overlap_discovery(request) if source.startswith("overlap/") else (result or {"ok": None})
elif operation == "acquire":
    result = acquire(params["item"], params.get("request"))
else:
    raise AssertionError(operation)
send({"kind": "response", "id": call["id"], "invocation": invocation, "result": result})
