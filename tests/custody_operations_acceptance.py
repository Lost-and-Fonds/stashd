"""Check both sides of Operations' custody offer and projection boundary."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import signal
import socket
import tempfile

from acceptance import PROJECT, await_state, database, run
from custody_acceptance import Vault, reap, stopped


def schedule(vault, label):
    result = vault.cli("operations:custody-schedule", f"urn:example:proof:{label}", "source-unchanged")
    return json.loads(result.stdout)["assignment_id"]


def work(vault):
    return ("operations:custody-work", str(vault.source))


def reconcile(vault, scope, *flags):
    return json.loads(vault.cli("operations:custody-reconcile", scope, *flags).stdout)


def history(sql, scope):
    return sql(f"""
        SELECT string_agg(coalesce(t.outcome,'open'), ',' ORDER BY t.id)
        FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.assignment_id='{scope}'
    """)


def expire(sql, scope):
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE ended_at IS NULL AND demand_id IN (SELECT id FROM demands WHERE assignment_id='{scope}')
    """)


def projection(sql, scope):
    return json.loads(sql(f"SELECT to_json(p)::text FROM custody_projections p WHERE assignment_id='{scope}'") or "null")


def offered_and_replaced(vault, sql):
    scope = schedule(vault, "replacement")
    with vault.authority():
        with vault.process(*work(vault), pause="custody-work-offered") as offered:
            stopped(offered)
            assert history(sql, scope) == "open"
            assert not (vault.journal / "scopes" / scope).exists()
            assert sql("SELECT is_called FROM operation_claim_turn") == "f"
            assert vault.cli("operations:work").stdout == ""
            reap(offered, signal.SIGKILL)
        expire(sql, scope)
        with vault.process(*work(vault), pause="custody-work-granted") as granted:
            stopped(granted)
            original = vault.submit("inspect", scope=scope)["live_grant"]
            assert original["epoch"] == 1 and history(sql, scope) == "interrupted,open"
            reap(granted, signal.SIGKILL)
            assert vault.submit("inspect", scope=scope)["live_grant"] == original
        assert reconcile(vault, scope)["epoch"] == 1
        assert projection(sql, scope)["latest_attempt"] == original["attempt"]
    # PostgreSQL keeps the offers across a fresh authority incarnation.
    with vault.authority() as authority:
        assert sql("SELECT 1") == "1"
        assert vault.submit("inspect", scope=scope)["live_grant"] is None
        expire(sql, scope)
        with vault.process(*work(vault), pause="custody-work-granted") as live_old:
            stopped(live_old)
            old = vault.submit("inspect", scope=scope)["live_grant"]
            assert old["epoch"] == 2
            reap(authority, signal.SIGKILL)
            expire(sql, scope)
            with vault.authority():
                # The SQL mirror still says epoch 1; it cannot grant work or reverse newer facts.
                assert projection(sql, scope)["epoch"] == 1
                vault.env["STASHD_CUSTODY_EXECUTION_FAIL"] = "1"
                with vault.process(*work(vault), pause="custody-work-granted") as replacement:
                    stopped(replacement)
                    vault.env.pop("STASHD_CUSTODY_EXECUTION_FAIL")
                    latest = vault.submit("inspect", scope=scope)["live_grant"]
                    assert latest["epoch"] == 3 and latest["attempt"] != old["attempt"]
                    live_old.send_signal(signal.SIGCONT)
                    _, err = live_old.communicate(timeout=10)
                    assert live_old.returncode != 0 and "Stale custody" in err
                    replacement.send_signal(signal.SIGCONT)
                    _, err = replacement.communicate(timeout=10)
                    assert replacement.returncode != 0 and "execution failure after custody settlement" in err
                facts = reconcile(vault, scope)
                assert facts["epoch"] == 3 and facts["settlement"]["outcome"] == "complete"
                saved = projection(sql, scope)
                assert saved["settlement"] == facts["settlement"] and saved["accepted_components"] == 1
                assert history(sql, scope) == "interrupted,interrupted,interrupted,failed"
                state = json.loads(vault.cli("operations:status", scope).stdout)
                assert state["state"] == "completed" and state["demands"][0]["last_failure"]["kind"] == "permanent"
                vault.verify(scope, ["activate", "activate", "activate", "renew", "accept", "settle"])
    print("Ungrounded offers, granted worker death, authority restart, live stale worker, replacement and post-settlement failure: passed")


def cancellation(vault, sql):
    scope = schedule(vault, "cancel-wins")
    path = vault.root.parent / "operations-verify.sock"
    vault.env["STASHD_CUSTODY_VERIFICATION_GATE"] = str(path)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate:
        gate.bind(str(path))
        gate.listen()
        gate.settimeout(10)
        with vault.authority(), vault.process(*work(vault)) as worker, gate.accept()[0] as verifying:
            facts = reconcile(vault, scope, "--cancel")
            assert facts["stopped"] and facts["accepted"] == 0
            assert projection(sql, scope)["stopped"] and history(sql, scope) == "open"
            processes = json.loads(vault.cli("operations:summary").stdout)["processes"]["workers"]
            assert worker.pid in {process["pid"] for process in processes}
            verifying.sendall(b"x")
            _, err = worker.communicate(timeout=10)
            assert worker.returncode != 0 and "scope is stopped" in err
            assert history(sql, scope) == "cancelled"
            assert not Path(f"/proc/{worker.pid}").exists()
            vault.verify(scope, ["activate", "renew", "stop"])
            queued = schedule(vault, "cancel-before-grant")
            assert reconcile(vault, queued, "--cancel")["epoch"] == 0
            assert vault.cli(*work(vault)).stdout == "" and history(sql, queued) == ""
            vault.verify(queued, ["stop"])
    vault.env.pop("STASHD_CUSTODY_VERIFICATION_GATE")

    scope = schedule(vault, "accept-wins")
    with vault.authority(), ExitStack() as stack:
        worker = stack.enter_context(vault.process(*work(vault), pause="custody-work-accepted"))
        stopped(worker)
        delayed = stack.enter_context(vault.process(
            "operations:custody-reconcile", scope, pause="custody-projection-read",
        ))
        stopped(delayed)
        terminal = reconcile(vault, scope, "--cancel")
        assert terminal["stopped"] and terminal["accepted"] == 1
        assert history(sql, scope) == "open" and projection(sql, scope)["stopped"]
        row_version = sql(f"SELECT xmin FROM custody_projections WHERE assignment_id='{scope}'")
        delayed.send_signal(signal.SIGCONT)
        out, err = delayed.communicate(timeout=10)
        assert delayed.returncode == 0, err
        assert json.loads(out)["sequence"] < terminal["sequence"]
        reconcile(vault, scope)
        assert sql(f"SELECT xmin FROM custody_projections WHERE assignment_id='{scope}'") == row_version
        assert projection(sql, scope)["sequence"] == terminal["sequence"]
        reap(worker, signal.SIGKILL)
        assert history(sql, scope) == "open"
        reconcile(vault, scope)
        assert history(sql, scope) == "cancelled"
        vault.verify(scope, ["activate", "renew", "accept", "stop"])
    print("Both cancellation orders, queued cancellation, process teardown and duplicate/delayed SQL projection: passed")


def renew_and_revoke(vault, sql):
    scope = schedule(vault, "revoked-after-preparation-failure")
    with vault.authority():
        result = vault.cli("operations:custody-work", str(vault.source.with_name("missing")), check=False)
        assert result.returncode != 0 and history(sql, scope) == "failed"
        assert vault.submit("inspect", scope=scope)["live_grant"] is None
        vault.verify(scope, ["activate", "revoke"])

    path = vault.root.parent / "renewal.sock"
    vault.env["STASHD_CUSTODY_VERIFICATION_GATE"] = str(path)
    vault.env["STASHD_CUSTODY_TEST_LEASE_MS"] = "1200"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate:
        gate.bind(str(path))
        gate.listen()
        gate.settimeout(10)
        with vault.authority(), vault.process(*work(vault)) as worker, gate.accept()[0] as verifying:
            await_state(lambda: vault.submit("inspect", scope=scope)["sequence"] >= 7)
            assert vault.submit("inspect", scope=scope)["live_grant"]["epoch"] == 2
            verifying.sendall(b"x")
            _, err = worker.communicate(timeout=10)
            assert worker.returncode == 0, err
            assert history(sql, scope) == "failed,succeeded" and projection(sql, scope)["accepted_components"] == 1
            from custody_acceptance import envelope
            journal = vault.journal / "scopes" / scope
            kinds = [envelope(path)[0]["event"]["kind"] for path in sorted(journal.glob("[0-9]*.json"))]
            assert kinds[:3] == ["activate", "revoke", "activate"]
            assert len(kinds[3:-2]) >= 4 and set(kinds[3:-2]) == {"renew"}
            assert kinds[-2:] == ["accept", "settle"]
            vault.verify(scope, kinds)
    for setting in ("STASHD_CUSTODY_VERIFICATION_GATE", "STASHD_CUSTODY_TEST_LEASE_MS"):
        vault.env.pop(setting)
    print("Definite worker failure revoked through custody; replacement renewed while payload verification blocked")


def database_gap(vault, sql, container):
    scope = schedule(vault, "postgres-gap")
    with vault.authority(), vault.process(*work(vault), pause="custody-work-granted") as worker:
        stopped(worker)
        assert history(sql, scope) == "open" and projection(sql, scope) is None
        expire(sql, scope)  # A stale SQL scheduling lease is not a custody fence.
        run("podman", "pause", container)
        try:
            denied = run("psql", vault.env["DATABASE_URL"], "-c", "select 1",
                         env={"PGCONNECT_TIMEOUT": "1"}, check=False)
            assert denied.returncode != 0
            worker.send_signal(signal.SIGCONT)
            facts = await_state(lambda: state if (state := vault.submit("inspect", scope=scope))["settlement"] else None)
            assert facts["accepted"] == 1 and facts["settlement"]["outcome"] == "complete"
            reap(worker, signal.SIGKILL)
            vault.verify(scope, ["activate", "renew", "accept", "settle"])
        finally:
            run("podman", "unpause", container)
        assert history(sql, scope) == "open" and projection(sql, scope) is None
        assert reconcile(vault, scope)["settlement"] == facts["settlement"]
        assert history(sql, scope) == "interrupted"
        rebuilt = projection(sql, scope)
        sql(f"DELETE FROM custody_projections WHERE assignment_id='{scope}'")
        reconcile(vault, scope)
        assert projection(sql, scope) == rebuilt
    print("Real PostgreSQL disconnected after grant; settlement survived and SQL projection reconstructed twice")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="custody-ops-", dir=PROJECT / ".local") as folder:
        lifecycle = {}
        with database(lifecycle=lifecycle) as (url, sql):
            vault = Vault(Path(folder) / "vault", args.fault_binary.resolve(), url)
            vault.cli("migrate", "--force")
            offered_and_replaced(vault, sql)
            cancellation(vault, sql)
            renew_and_revoke(vault, sql)
            database_gap(vault, sql, lifecycle["container"])


if __name__ == "__main__":
    main()
