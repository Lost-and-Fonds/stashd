"""Disposable v0.20 browser acceptance. Requires a fresh delegated unit and proof build."""

import hashlib
import json
import os
import secrets
import subprocess
import sys
import tempfile
from contextlib import ExitStack, contextmanager
from pathlib import Path

import acceptance

if os.environ.get("STASHD_BROWSER_TEST_BINARY"):
    acceptance.BIN = Path(os.environ["STASHD_BROWSER_TEST_BINARY"]).resolve(strict=True)

from acceptance import BIN, PROJECT, await_state, cli, database, reply
from browser_acceptance import Client, server
from custody_acceptance import stopped
from progressive_acquisition_acceptance import (
    configure_cgroup,
    group_limits,
    independently_verify,
    setup,
)


@contextmanager
def supervised(env):
    with subprocess.Popen(
        [BIN, "operations:work", "--watch", "--concurrency", "2"], cwd=PROJECT, env=env
    ) as proc:
        try:

            def ready():
                assert proc.poll() is None, proc.returncode
                return Path(env["STASHD_BROWSER_SOCKET"]).is_socket()

            await_state(ready)
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                assert proc.wait(timeout=45) == 0


def exercise(root, url, sql, deployment):
    vault, revision = setup(root, url, BIN, deployment)
    env = vault.env
    env.update(
        APP_KEY=secrets.token_urlsafe(24),
        STASHD_BROWSER_VAULT=vault.identity,
        STASHD_BROWSER_SOCKET=str(root / "work.sock"),
        TOKIO_WORKER_THREADS="3",
    )
    (root / "public").symlink_to(PROJECT / "frontend/dist")
    password = secrets.token_urlsafe(24)
    subprocess.run(
        [BIN, "browser:create-owner", "owner"],
        input=password,
        text=True,
        env=env,
        check=True,
    )
    inputs = {}
    for name, source in [
        ("service", "plain/http/3"),
        ("partial", "retry/batch/1"),
        ("stop", "hold/cancel/1"),
        ("failure", "incompatible/fail/1"),
        ("desktop", "plain/desktop/4"),
        ("phone", "plain/phone/4"),
        ("paused", "interrupt/paused/1"),
        ("recovery", "hold/recover/1"),
        ("lost", "plain/lost/1"),
    ]:
        key = reply(
            env,
            "input:create-external",
            "notebook-input",
            revision,
            "input",
            f"fixture:v020:{source}",
            "--producer-namespace",
            "notebook-demo-editions",
        )["id"]
        stash = reply(env, "stash:create", name)["id"]
        cli(env, "stash:input:attach", stash, key)
        inputs[name] = (key, stash)
    assert reply(env, "vault:rebuild-projection")["items"] == 0
    with vault.authority(), server(root, env) as base, ExitStack() as workers:
        workers.enter_context(supervised(env))
        c = Client(base)

        def get(path):
            return c.request("/api/v1/" + path)

        def post(action, **fields):
            return c.request("/api/v1/work", 202, dict(action=action, **fields))

        def operation(id):
            return get("operations/" + id)["operation"]

        def wait_for(id, phase):
            def check():
                op = operation(id)
                if op["job"]["phase"] == phase:
                    return op
                assert op["job"]["phase"] not in ("failed", "completed", "cancelled"), (
                    op
                )

            return await_state(check, 35)

        def discover(name, action="complete"):
            key, stash = inputs[name]
            receipt = post(action, input=key)
            op = wait_for(receipt["assignment_id"], "completed")
            items = get("stashes/" + stash)["items"]
            assert op["job"]["intent"] == action and op["job"]["discovered"] == len(
                items
            )
            return items

        def acquire(name, items):
            receipt = post(
                "acquire",
                input=inputs[name][0],
                observations=[r["selection"]["observation"] for r in items],
            )
            ids = [r["assignment_id"] for r in receipt["selections"]]
            assert all(ids), receipt
            return ids

        c.request("/login")
        c.request("/api/v1/auth/login", 200, {"username": "owner", "password": password})
        c.event()
        await_state(lambda: (get("status")["worker"] or {}).get("custody"))
        rows = discover("service", "refresh")
        first, second = acquire("service", rows[:2])
        for id in (first, second):
            done = wait_for(id, "completed")
            assert done["job"]["publication"] == "preserved", done
            assert done["progress"]["transferred"] > 0, done
            assert get("operations/" + id)["attempts"][0]["outcome"] == "succeeded"
            result = json.loads(
                sql(f"select result from demands where assignment_id='{id}'")
            )
            assert independently_verify(vault, result, None) >= 2
        await_state(lambda: len(get("vault")["items"]) == 2)
        assert not get("items/" + rows[2]["id"])["record"]
        assert acquire("service", rows[:2]) == [first, second]
        assert sql("select count(*) from acquisitions") == "2"
        again = discover("service")
        assert [r["id"] for r in rows] == [r["id"] for r in again]
        (repeat,) = acquire("service", again[:1])
        assert repeat != first
        wait_for(repeat, "completed")
        await_state(lambda: get("items/" + rows[0]["id"])["versions"] == ["v2", "v1"])
        assert (
            get("items/" + rows[0]["id"] + "?version=v1")["record"]["version"] == "v1"
        )
        print(
            "Exact selectors, byte counters, two publications, idempotence, historical versions passed"
        )
        partial_rows = discover("partial")
        (partial,) = acquire("partial", partial_rows)
        assert wait_for(partial, "completed")["job"]["publication"] == "partial"
        await_state(lambda: "retry_missing" in operation(partial)["actions"])
        await_state(lambda: get("items/" + partial_rows[0]["id"])["item"]["incomplete"])
        assert get("stashes/" + inputs["partial"][1])["items"][0]["incomplete"]
        follow = post("retry_missing", assignment=partial)["assignment_id"]
        assert wait_for(follow, "completed")["job"]["publication"] == "preserved"
        (held,) = acquire("stop", discover("stop"))
        await_state(
            lambda: (
                ((operation(held)["progress"] or {}).get("custody") or {}).get(
                    "accepted"
                )
                == 1
            )
        )
        post("cancel", assignment=held)
        wait_for(held, "cancelled")
        await_state(lambda: "resume_capture" in operation(held)["actions"])
        resumed = post("resume_capture", assignment=held)["assignment_id"]
        assert wait_for(resumed, "completed")["job"]["publication"] == "preserved"
        assert operation(resumed)["job"]["predecessor"] == held
        (failing,) = acquire("failure", discover("failure"))
        wait_for(failing, "failed")
        failed = get("operations/" + failing)
        assert (
            len(failed["attempts"]) >= 2
            and failed["attempts"][0]["failure"] == "invalid-data"
        )
        assert "retry" in failed["operation"]["actions"]
        retried = post("retry", assignment=failing)["assignment_id"]
        assert retried != failing
        wait_for(retried, "failed")
        assert "retry" not in operation(failing)["actions"]
        print(
            "Partial publication, Retry Missing, post-receipt cancellation, Resume and terminal failure passed"
        )
        (paused,) = acquire("paused", discover("paused"))
        wait_for(paused, "retry_delayed")
        post("pause", assignment=paused)
        wait_for(paused, "paused")
        post("resume", assignment=paused)
        wait_for(paused, "completed")
        assert len(get("operations/" + paused)["attempts"]) >= 2
        print("Interrupted progressive transfer, pause and compatible recovery passed")
        lost_rows = discover("lost")
        workers.close()
        with supervised(
            dict(env, STASHD_PUBLICATION_PAUSE="acquisition-before-projection")
        ) as process:
            (lost,) = acquire("lost", lost_rows)
            stopped(process)
            process.kill()
            process.wait(timeout=10)
        assert (
            sql(f"select result is null from demands where assignment_id='{lost}'")
            == "t"
        )
        # The previous supervisor is dead. Leave its lease intact, so a new
        # claim cannot mask a missing web reconciliation implementation.
        workers.enter_context(supervised(env))
        await_state(lambda: "reconcile" in operation(lost)["actions"])
        post("reconcile", assignment=lost)
        assert wait_for(lost, "completed")["job"]["publication"] == "preserved"
        await_state(lambda: get("items/" + lost_rows[0]["id"])["versions"] == ["v1"])
        assert get("operations/" + lost)["attempts"][0]["outcome"] == "interrupted"
        print(
            "Lost worker after publication: replayed cursor, exact index, reconciled Demand without successful Attempt"
        )
        get("status")
        subprocess.run(
            ["node", "contract/verify.mjs", "--worker"],
            cwd=PROJECT / "frontend",
            input=json.dumps(c.examples),
            text=True,
            check=True,
        )
        if "--http-only" not in sys.argv:
            subprocess.run(
                ["npm", "test", "--", "operations.spec.ts"],
                cwd=PROJECT / "frontend",
                env=dict(
                    os.environ,
                    STASHD_BASE_URL=base,
                    STASHD_TEST_PASSWORD=password,
                    STASHD_TEST_OPERATIONS="1",
                ),
                check=True,
            )
        await_state(lambda: get("status")["ledger"]["leased_attempts"] == 0)
        print("Browser Operations passed")


def main():
    deployment = configure_cgroup()
    group_limits(deployment, 24, 384 * 1024**2, 200000)
    for suffix in ("", ".discovery"):
        group = deployment / (hashlib.sha256(b"notebook-input").hexdigest() + suffix)
        group.mkdir()
        group_limits(group, 12, 192 * 1024**2, 100000)
    with (
        tempfile.TemporaryDirectory(dir=Path(sys.argv[1]).resolve()) as folder,
        database() as (url, sql),
    ):
        exercise(Path(folder), url, sql, deployment)


if __name__ == "__main__":
    main()
