"""Execute canonical helper events through a real sandboxed child."""

import json
import re
import time


PREFIX = "io-host.helper-process."
UNSUPPORTED = {
    "slow_consumer": "canonical one-hour delay exceeds this host's 30-minute invocation ceiling",
}


def spawn(peer, program, writer=None):
    return peer.callback("io-host.start-helper", name="python3", args=["-c", program],
                         input=None, output=writer, credentials=[])["ok"]


def drain(peer, helper):
    events = []
    while True:
        poll = peer.callback(PREFIX + "next-event", self=helper, **{"wait-ms": 1000})
        assert not poll["invocation-cancel-requested"]
        state = poll["state"]
        if state == "pending":
            continue
        assert state["tag"] == "event", poll
        event = state["value"]
        if event["tag"] == "terminal":
            assert peer.callback(PREFIX + "cancel", self=helper) is None
            for _ in range(2):
                assert peer.callback(PREFIX + "next-event", self=helper, **{"wait-ms": 0}) == {
                    "invocation-cancel-requested": False, "state": "end",
                }
            peer.drop(helper)
            return events, event["value"]
        events.append(event)


def output_events(events):
    groups = []
    for event in events:
        assert event["tag"] == "output", event
        channel, data = event["value"]["channel"], bytes(event["value"]["bytes"])
        assert data
        if groups and groups[-1][0] == channel:
            groups[-1][1].extend(data)
        else:
            groups.append((channel, bytearray(data)))
    return [(channel, bytes(data)) for channel, data in groups]


def bytes_from(output):
    if "bytes_hex" in output:
        return bytes.fromhex(output["bytes_hex"])
    count, = re.fullmatch(r"bytes 0x00 through 0xff repeated (\d+) times", output["bytes_pattern"]).groups()
    return bytes(range(256)) * int(count)


def expect_terminal(peer, sample, actual):
    if isinstance(sample, str):
        assert actual == sample, actual
    else:
        tag, = sample
        assert actual["tag"] == tag, actual
        if tag == "exited":
            assert actual == peer.variant(tag, sample[tag]), actual
        else:
            assert tag == "failed" and isinstance(actual["value"], str) and actual["value"], actual


def event_case(peer, case):
    examples = case.get("events", [])
    chunks = [(line["output"]["channel"], bytes_from(line["output"])) for line in examples if "output" in line]
    expected = case["terminal"] if "terminal" in case else examples[-1]["terminal"]
    groups = output_events([peer.variant("output", {"channel": name, "bytes": list(data)}) for name, data in chunks])
    program = ["import os, sys, time"]
    for channel, data in groups:
        fd = 1 if channel == "stdout" else 2
        program.append(f"os.write({fd}, {data!r})")
        if len(groups) > 1:
            program.append("time.sleep(0.25)")
    wake = expected in ("cancelled", "timed-out")
    writer = None
    if wake:
        program.append("time.sleep(30)")
    elif "exited" in expected:
        program.append(f"sys.exit({expected['exited']['code']})")
    elif case["name"] == "child-crash-retains-output":
        program.append("os.kill(os.getpid(), 9)")
    else:
        assert "failed" in expected
        area = peer.callback("io-host.open-staging-area")
        writer = peer.callback("io-host.staging-area.create", self=area, **{"media-type": None, "metadata": []})["ok"]
        program.extend([
            "for _ in range(256): sys.stdout.buffer.write(bytes(65536))",
            "sys.stdout.buffer.write(b'x')",
            "sys.stdout.buffer.flush()",
        ])
    helper = spawn(peer, "\n".join(program), writer)
    if expected == "cancelled":
        # Let the host drain the bytes while the event consumer is idle.
        if chunks:
            time.sleep(0.35)
        assert peer.callback(PREFIX + "cancel", self=helper) is None
    if case.get("race") == ["exited", "cancel"]:
        time.sleep(0.35)
        assert peer.callback(PREFIX + "cancel", self=helper) is None
    events, terminal = drain(peer, helper)
    observed = output_events([event for event in events if writer is None or event["tag"] != "stdout-activity"])
    assert observed == groups, (observed, groups)
    if "frame_max_bytes" in case:
        assert peer.receive_limit == case["frame_max_bytes"]
        assert sum(len(data) for _, data in observed) == case["logical_output_byte_count"] and len(events) > 1
    if case["name"] != "child-crash-retains-output":
        expect_terminal(peer, expected, terminal)
    return terminal


def staged_stdout(peer, vector, request):
    events = vector["events"]
    total = vector["activity_counts"][-1]
    assert total == vector["stdout_activity_event"]["stdout-activity"]
    position = peer.update(request["position"], [
        peer.variant("declare-asset", {"asset-key": "helper", "size": peer.variant("exact", str(total))}),
        peer.variant("declare-component", {"key": peer.key("helper", "content"), "exact-bytes": str(total)}),
    ])
    resource = peer.callback(peer.INPUT + "reserve", key=peer.key("helper", "content"))["ok"]["value"]["reservation"]
    writer = peer.callback(peer.RESERVATION + "open-writer", self=resource,
                           **{"media-type": "application/octet-stream", "metadata": []})["ok"]
    program = ["import os, sys", "block = bytes(65536)"]
    prior = 0
    for entry in events:
        if "stdout-activity" in entry:
            size = entry["stdout-activity"] - prior
            program.extend([
                f"for _ in range({size // 65536}): sys.stdout.buffer.write(block)",
                f"sys.stdout.buffer.write(block[:{size % 65536}])",
                "sys.stdout.buffer.flush()",
            ])
            prior += size
        elif "output" in entry:
            assert entry["output"]["channel"] == "stderr"
            program.append(f"os.write(2, {bytes_from(entry['output'])!r})")
    helper = spawn(peer, "\n".join(program), writer)
    time.sleep(1)
    first = peer.callback(PREFIX + "next-event", self=helper, **{"wait-ms": 0})
    assert not first["invocation-cancel-requested"] and first["state"]["tag"] == "event", first
    first_event = first["state"]["value"]
    assert first_event["tag"] == "stdout-activity" and int(first_event["value"]) > 0, first_event
    remaining, terminal = drain(peer, helper)
    observed = [first_event, *remaining]
    expected = events[-1]["terminal"]["exited"]
    assert terminal == peer.variant("exited", {"code": expected["code"], "output": writer})
    assert expected["output"]["$resource"]["type"] == writer["$resource"]["type"]
    activity = [event["value"] for event in observed if event["tag"] == "stdout-activity"]
    counts = [int(value) for value in activity]
    assert all(isinstance(value, str) for value in activity)
    assert counts and counts == sorted(set(counts)) and counts[-1] == total
    assert output_events(event for event in observed if event["tag"] != "stdout-activity") == [
        ("stderr", bytes_from(entry["output"])) for entry in events if "output" in entry
    ]
    artifact = peer.callback(peer.WRITER + "finish", self=writer)["ok"]
    assert artifact["size-bytes"] == str(total)
    receipt = peer.callback(peer.RESERVATION + "checkpoint", self=resource, artifact=artifact, continuation="keep")["ok"]
    assert receipt["size-bytes"] == str(total)
    return peer.update(position, [peer.seal("helper"), peer.variant("seal-scope", "complete")])


def run(case, vectors, peer, request):
    if case == "staged_stdout":
        position = staged_stdout(peer, vectors[case], request)
    else:
        position = request["position"]
        if case == "ownership":
            assert vectors[case]["abnormal-or-drop"]
            area = peer.callback("io-host.open-staging-area")
            writer = peer.callback("io-host.staging-area.create", self=area, **{"media-type": None, "metadata": []})["ok"]
            helper = spawn(peer, "import time; time.sleep(30)", writer)
            assert peer.callback(PREFIX + "cancel", self=helper) is None
            assert drain(peer, helper) == ([], "cancelled")
        elif case == "lifecycle":
            rules = vectors[case]
            assert (rules["terminal_event_count"], rules["events_after_terminal"], rules["eof_after_terminal_consumed"]) == (1, 0, True)
            event_case(peer, next(row for row in vectors["event_order"] if row["name"] == "stdout-only-live"))
            assert rules["dropping_live_resource_terminates_and_reaps_child"]
            peer.drop(spawn(peer, "import time; time.sleep(30)"))
            assert rules["invocation_end_terminates_and_reaps_child"]
            spawn(peer, "import time; time.sleep(30)")
        else:
            if case == "unstaged_stdout":
                assert all(vectors[case].values())
                case = "zero-exit-after-output"
            observed = event_case(peer, next(row for row in vectors["event_order"] if row["name"] == case))
            if case == "child-crash-retains-output":
                # Carry the raw observation across the process boundary so a mismatch identifies the actual exit kind.
                outcome = peer.variant("indeterminate", {
                    "message": "Observed helper terminal after child signal",
                    "evidence": [{"schema": "fixture:helper-terminal", "json": json.dumps(observed)}],
                })
                position = peer.update(position, [peer.variant("seal-scope", outcome)])
                return {"ok": {"scope-revision": position["scope-revision"], "outcome": outcome}}
        position = peer.update(position, [peer.variant("seal-scope", "complete")])
    return {"ok": {"scope-revision": position["scope-revision"], "outcome": "complete"}}
