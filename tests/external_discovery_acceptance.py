"""Test external discovery over real sandboxed RPC and PostgreSQL commit failures."""

import argparse
import json
from pathlib import Path
import shutil
import tempfile

from acceptance import PROJECT, application, cli, database, reply
from discovery_acceptance import pages
from plugin_acceptance import copy_sdk


def contract(workspace, fixture, url, sql):
    store = workspace / "installed"
    store.mkdir(mode=0o700)
    env = application(workspace / "no-vault", url)
    del env["VAULT_ROOT"]
    env["STASHD_PLUGIN_ROOT"] = str(store)
    observed = {**env, "RUST_LOG": "debug", "LOG_CHANNEL": "stderr"}
    cli(env, "migrate", "--force")
    package = workspace / "sdk"
    copy_sdk(fixture, package)
    pin = reply(env, "plugin:install", str(package))["revision"]
    configured = reply(env, "input:create-external", "minimal-input", pin, "input", "fixture:binary")
    assert configured["resolved"] == "binary"
    assert reply(env, "input:create-external", "minimal-input", pin, "input", "fixture:binary") == configured

    def acquire_run(input_id, intent="complete"):
        return reply(env, "input:discover", input_id, "--intent", intent)

    input_id = configured["id"]
    stash = reply(env, "stash:create", "Published SDK sources")["id"]
    cli(env, "stash:input:attach", stash, input_id)
    first = acquire_run(input_id)
    run = first["run_id"]
    assert reply(env, "input:discover", input_id, "--interactive") == first
    assert sql("SELECT count(*) FROM demands") == "1"
    assert cli(env, "input:discover", input_id, "--intent", "refresh", check=False).returncode != 0
    sql("""
        CREATE FUNCTION reject_terminal() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.coverage IS NOT NULL THEN RAISE EXCEPTION 'fault at commit'; END IF; RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER reject_terminal AFTER UPDATE ON discovery_runs
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_terminal();
    """)
    after_rejection = cli(observed, "operations:work").stderr
    assert after_rejection.count("DiscoveryCheckpointCommitted") == 1 and run in after_rejection
    assert "DiscoveryRunCompleted" not in after_rejection
    assert reply(env, "operations:status", first["assignment_id"])["state"] == "failed"
    status = reply(env, "input:discovery", run)
    assert status["batches"] == 1 and status["items"] == 1 and status["coverage"] is None
    assert json.loads(status["continuation"]) == "after-binary"
    before = pages(env, "input:discoveries", run)
    assert len(before) == 1 and before[0]["observation"]["reference"] == "fixture:bytes"
    assert len(pages(env, "stash:items", stash)) == 1
    sql("DROP TRIGGER reject_terminal ON discovery_runs")

    # Install a changed revision and take the configured one offline during resume.
    # It must fail closed, and only the old package can finish the same Run.
    entry = package / "input.php"
    entry.write_text(entry.read_text().replace("after-binary", "new-checkpoint"))
    assert reply(env, "plugin:install", str(package))["revision"] != pin
    installed, unavailable = store / pin, workspace / "offline-revision"
    installed.rename(unavailable)
    missing = acquire_run(input_id)
    assert missing["run_id"] == run and missing["assignment_id"] != first["assignment_id"]
    reply(env, "operations:work")
    assert reply(env, "operations:status", missing["assignment_id"])["state"] == "failed"
    assert reply(env, "input:discovery", run)["batches"] == 1
    unavailable.rename(installed)
    resumed = acquire_run(input_id)
    assert resumed["run_id"] == run and resumed["assignment_id"] != missing["assignment_id"]
    after_resume = cli(observed, "operations:work").stderr
    assert after_resume.count("DiscoveryRunCompleted") == 1 and run in after_resume
    assert "DiscoveryCheckpointCommitted" not in after_resume
    status = reply(env, "input:discovery", run)
    assert status["coverage"] == {"kind": "exhaustive", "refresh_state": None}
    assert status["batches"] == 2 and status["continuation"] is None
    assert pages(env, "input:discoveries", run) == before

    package = workspace / "peer"
    package.mkdir()
    peer = package / "wire.php"
    shutil.copyfile(PROJECT / "tests/fixtures/discovery_peer.php", peer)
    peer.chmod(0o700)
    (package / "stashd-plugin.json").write_text(json.dumps({
        "id": "discovery-peer", "version": "1", "contract": "stashd:plugin@0.19.0",
        "components": {"input": {"world": "input-world", "artifact": peer.name}},
    }))
    pin = reply(env, "plugin:install", str(package))["revision"]

    def configure(source):
        return reply(env, "input:create-external", "discovery-peer", pin, "input", source)["id"]

    for mode in ("over-limit", "invalid-partial", "no-terminal"):
        admitted = acquire_run(configure(mode))
        reply(env, "operations:work")
        assert reply(env, "operations:status", admitted["assignment_id"])["state"] == "failed"
        status = reply(env, "input:discovery", admitted["run_id"])
        assert status["batches"] == status["items"] == 0 and status["coverage"] is None

    lost = acquire_run(configure("lost-terminal"))
    reply(env, "operations:work")
    status = reply(env, "operations:status", lost["assignment_id"])
    assert status["state"] == "completed", status
    assert reply(env, "input:discovery", lost["run_id"])["coverage"]["kind"] == "exhaustive"
    item = pages(env, "input:discoveries", lost["run_id"])[0]["observation"]
    assert item["id"] == "α" * 1800 + "\0item" and item["reference"] == "reference\0"
    assert item["size-bytes"] == str(2**64 - 1)

    refresh = configure("refresh")
    base = acquire_run(refresh)
    reply(env, "operations:work")
    assert reply(env, "input:discovery", base["run_id"])["coverage"]["refresh_state"] == "\0baselineλ"
    assert reply(env, "input:discovery", base["run_id"])["items"] == 1
    for _ in range(2):
        partial = acquire_run(refresh, "refresh")
        reply(env, "operations:work")
        coverage = reply(env, "input:discovery", partial["run_id"])["coverage"]
        assert coverage["kind"] == "partial" and coverage["deficiencies"][0]["disposition"] == "unknown"
        assert pages(env, "input:discoveries", base["run_id"]) == pages(env, "input:discoveries", partial["run_id"])
    assert json.loads(sql(f"SELECT refresh_state FROM external_input_pins WHERE input_id='{refresh}'")) == "\0baselineλ"
    print("External discovery: unmodified SDK restart, exact pin, rejected batches, lost terminal acknowledgment and refresh baselines passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="external-discovery-", dir=local) as folder:
        with database() as (url, sql):
            contract(Path(folder), args.fixture.resolve(), url, sql)


if __name__ == "__main__":
    main()
