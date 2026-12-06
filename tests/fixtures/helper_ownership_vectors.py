"""Exercise forbidden uses of real helper-owned resources on separate channels."""

CASES = {
    "ownership-running-output": "while-running",
    "ownership-start-error-output": "start-failure-after-request-acceptance",
    "ownership-start-error-input": "start-failure-after-request-acceptance",
    "lifecycle-launch-failure": "start-failure-after-request-acceptance",
}


def run(case, vectors, peer):
    assert vectors["ownership"][CASES[case]]
    area = peer.callback("io-host.open-staging-area")
    writer = peer.callback("io-host.staging-area.create", self=area, **{"media-type": None, "metadata": []})["ok"]
    assert peer.callback(peer.WRITER + "write", self=writer, bytes=[0]) == {"ok": None}
    if case.endswith("-input"):
        descriptor = peer.callback(peer.WRITER + "finish", self=writer)["ok"]
        stream = peer.callback("io-host.open-staged-artifact", artifact=descriptor, offset="0", length=None)["ok"]
        writer = None
    else:
        stream = None
    live = case == "ownership-running-output"
    launch_failure = case == "lifecycle-launch-failure"
    if live:
        name, args = "sleep", ["30"]
    elif launch_failure:
        name, args = "python3", ["-c", "raise AssertionError('helper must not launch')"]
    else:
        name, args = "fixture-not-approved", []
    helper = peer.callback("io-host.start-helper", name=name, args=args, input=stream, output=writer, credentials=[])
    assert ("ok" in helper) == live, helper
    if launch_failure:
        rule = vectors["lifecycle"]["start_failure"]
        assert rule["child_exit"] is False and rule["returned_as"] == f"helper-error.{helper['error']['tag']}", helper
    if stream is not None:
        peer.callback("io-host.byte-stream.read", self=stream)
    else:
        peer.callback(peer.WRITER + "finish", self=writer)
    raise AssertionError("Core accepted a callback on a consumed helper resource")
