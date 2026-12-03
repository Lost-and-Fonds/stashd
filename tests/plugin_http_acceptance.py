"""Exercise real host-mediated HTTPS with server, PostgreSQL and Vault witnesses."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import shutil
import ssl
import tempfile
from threading import Thread

import acceptance
from acceptance import PROJECT, cli, database, reply, run, snapshot
from custody_acceptance import Vault
from discovery_acceptance import pages
from plugin_acceptance import reject
from publication_acceptance import object_path, physical


DATA = b"\x00\xff\x80A" + b"\xff" * 5000
AUTHORITY = "stashd-test-origin.invalid"


def certificates(workspace):
    ca, key, server, server_key, csr, ext = [
        workspace / name for name in ("ca.pem", "ca.key", "server.pem", "server.key", "server.csr", "ext")
    ]
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=Isolated Stashd Test CA", "-out", str(ca), "-keyout", str(key))
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes",
        "-subj", f"/CN={AUTHORITY}", "-keyout", str(server_key), "-out", str(csr))
    ext.write_text(f"subjectAltName=DNS:{AUTHORITY}\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(key),
        "-CAcreateserial", "-out", str(server), "-days", "1", "-extfile", str(ext))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(server, server_key)
    return ca.read_text(), context


@contextmanager
def listener(handler, tls=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()


def proof(workspace, authority, sql):
    network, trap = [], []
    rate_acquisition = False
    vault = authority.root
    store, grants, package = [workspace / name for name in ("store", "grants", "peer")]
    for directory in (store, grants, package):
        directory.mkdir(mode=0o700)
    env = {**authority.env, "STASHD_PLUGIN_ROOT": str(store),
           "STASHD_PLUGIN_HTTP_GRANTS": str(grants)}
    entry = package / "http_peer.php"
    shutil.copyfile(PROJECT / "tests/fixtures/http_peer.php", entry)
    entry.chmod(0o700)
    component = {"artifact": entry.name, "world": "input-world"}
    manifest = package / "stashd-plugin.json"
    manifest.write_text(json.dumps({
        "id": "http-peer", "version": "1", "contract": "stashd:plugin@0.19.0",
        "components": {"input": {**component, "credential_slots": {
            "session": {"label": "Bearer session", "required": True}}}, "other": component},
    }))
    cli(env, "migrate", "--force")
    def archive_snapshot():
        return {key: value for key, value in snapshot(vault).items() if "stashd-custody" not in str(key)}
    revision = reply(env, "plugin:install", str(package))["revision"]
    grant = grants / revision / "input"
    grant.mkdir(parents=True)
    policy, credential = grant / "http.json", grant / "session.token"
    initial, rotated = secrets.token_hex(16), secrets.token_hex(16)

    def private(path, content):
        temporary = path.with_suffix(".writing")
        temporary.write_text(content)
        temporary.chmod(0o600)
        temporary.replace(path)

    ca, tls = certificates(workspace)

    class Server(BaseHTTPRequestHandler):
        def dispatch(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            network.append((self.command, self.path, self.headers, body))
            status, data, headers = 200, b"", []
            if self.path == "/redirect":
                status, headers = 307, [("Location", f"http://127.0.0.1:{trap_port}/escape")]
            elif self.path == "/auth-failed":
                status = 401
            elif self.path == "/rate":
                status = 429
            elif self.path == "/rotate":
                private(credential, rotated)
            elif self.path == "/remove":
                credential.unlink()
            elif self.path == "/revoke":
                policy.unlink()
            elif self.path == "/data" and rate_acquisition and self.command == "GET" and self.server.server_port == port:
                status, headers = 429, [("Retry-After", "60")]
            elif self.path == "/data":
                status, data, headers = 206, DATA, [("X-Witness", "one"), ("X-Witness", "two")]
            elif self.path == "/upload":
                data = body
            self.send_response(status)
            for key, value in headers:
                self.send_header(key, value)
            length = {"/oversize": 17 * 1024**2, "/truncated": 300}.get(self.path, len(data))
            self.send_header("Content-Length", str(length))
            self.end_headers()
            self.wfile.write(data)

        do_GET = do_POST = do_PROPFIND = dispatch

        def log_message(self, *args):
            pass

    class Trap(Server):
        def dispatch(self):
            trap.append(self.path)
            super().dispatch()

        do_CONNECT = do_GET = dispatch

    with listener(Trap) as trap_port, listener(Server, tls) as port, listener(Server, tls) as unaffected_port:
        origin = f"https://{AUTHORITY}:{port}"
        policy_values = {"origin": origin, "address": "127.0.0.1", "ca_pem": ca,
                         "credential": {"slot": "session", "id": "fixture-reference"}}
        env.update(HTTPS_PROXY=f"http://127.0.0.1:{trap_port}", HTTP_PROXY=f"http://127.0.0.1:{trap_port}")

        def call(mode, method="resolve", component="input", pin=revision):
            return ("input:external", "http-peer", pin, component, method, f"{mode}|{origin}")

        assert reply(env, *call("no-config", "can-resolve"))["result"] is True
        reject(env, "Unexpected or excessive RPC capability call", *call("probe-http", "can-resolve"))
        for exposed in (Path("/usr"), store / revision):
            reject({**env, "STASHD_PLUGIN_HTTP_GRANTS": str(exposed)},
                   "Plugin HTTP grants directory overlaps sandbox files", *call("unconfigured"))
        reject(env, "Required Input credential binding is missing", *call("unconfigured"))
        assert reply(env, *call("denied", component="other"))["result"]["ok"]
        private(credential, initial)
        private(policy, json.dumps({**policy_values, "ca_pem": None}))
        assert reply(env, *call("untrusted"))["result"]["ok"]
        private(policy, json.dumps(policy_values))
        reject(env, "Invalid HTTP method token", *call("invalid-method"))
        assert not network and not trap

        assert reply(env, *call("revocation"))["result"]["ok"]
        assert [path for _, path, _, _ in network] == ["/redirect", "/auth-failed", "/rate", "/rotate", "/remove", "/revoke"]
        assert [headers.get("Authorization") for _, _, headers, _ in network] == [
            f"Bearer {initial}", f"Bearer {initial}", f"Bearer {initial}", f"Bearer {initial}",
            f"Bearer {rotated}", None,
        ]
        assert not credential.exists() and not policy.exists() and not trap
        assert reply(env, *call("denied", component="other"))["result"]["ok"]

        private(policy, json.dumps(policy_values))
        private(credential, initial)
        assert reply(env, *call("body-fault"))["result"]["ok"]
        assert [path for _, path, _, _ in network[-2:]] == ["/oversize", "/truncated"]
        manifest.write_text(manifest.read_text().replace('"version": "1"', '"version": "2"'))
        updated = reply(env, "plugin:install", str(package))["revision"]
        assert updated != revision
        reject(env, "Required Input credential binding is missing", *call("unconfigured", pin=updated))

        def discovered(mode, pin=revision, authority=origin):
            source = f"{mode}|{authority}"
            input_id = reply(env, "input:create-external", "http-peer", pin, "input", source)["id"]
            receipt = reply(env, "input:discover", input_id)
            reply(env, "operations:work")
            run_id = receipt["run_id"]
            assert sql(f"SELECT coverage->>'kind' FROM discovery_runs WHERE id='{run_id}'") == "exhaustive"
            assert len(pages(env, "input:discoveries", run_id)) == 1
            return run_id

        def staged(mode):
            run_id = discovered(mode)
            reply(env, "input:acquire", run_id)
            reply(env, "operations:work")
            return run_id

        saved = staged("archive")
        row, = pages(env, "input:acquisitions", saved)
        assert row["status"] == "preserved"
        item = row["result"]["item"]["object_id"]
        item_file = object_path(vault, item) / "v1/content/item.json"
        archive = json.loads(item_file.read_text())
        asset, = archive["pins"]
        physical(vault, item, "v1")
        physical(vault, asset["object_id"], "v1")
        assert (object_path(vault, asset["object_id"]) / "v1/content/data.bin").read_bytes() == DATA
        assert "fixture-reference" not in item_file.read_text() and initial not in item_file.read_text()
        before = archive_snapshot()
        refused = staged("consumed")
        row, = pages(env, "input:acquisitions", refused)
        assert row["error"] == "Unknown or dropped staging resource" and archive_snapshot() == before
        assert [path for _, path, _, _ in network[8:]] == ["/data", "/data", "/data", "/upload"] * 2
        observed = [headers for method, _, headers, _ in network if method == "PROPFIND"]
        assert len(observed) == 2 and all(
            headers.get_all("X-Repeat") == ["one", "two"] and headers["Range"] == "bytes=0-5003"
            and headers["If-Match"] == '"fixture"' and headers["Host"] == f"{AUTHORITY}:{port}"
            for headers in observed
        )
        assert [data for method, _, _, data in network if method == "POST"] == [b"\xff\x80"] * 2
        assert not trap

        unaffected = f"https://{AUTHORITY}:{unaffected_port}"
        other_policy = {**policy_values, "origin": unaffected}
        manifest.write_text(manifest.read_text().replace('"version": "2"', '"version": "3"'))
        other_pin = reply(env, "plugin:install", str(package))["revision"]
        for pin, value in ((updated, policy_values), (other_pin, other_policy)):
            path = grants / pin / "input"
            path.mkdir(parents=True)
            private(path / "http.json", json.dumps(value))
            private(path / "session.token", initial)

        first = discovered("cooldown-first")
        nearby = [discovered(f"cooldown-{index}", updated) for index in range(4)]
        independent = discovered("unaffected", other_pin, unaffected)
        requests = [first, *nearby, independent]
        jobs = {run_id: reply(env, "input:acquire", run_id)["assignment_id"] for run_id in requests}
        preceding = len(network)
        before = archive_snapshot()
        rate_acquisition = True
        assert reply(env, "operations:work")["assignment_id"] == jobs[first]
        assert len(network) == preceding + 1 and archive_snapshot() == before
        assert sql(f"""
            SELECT origin='{origin}' AND blocked_until BETWEEN clock_timestamp()+interval '55 seconds'
             AND clock_timestamp()+interval '61 seconds' FROM provider_cooldowns
        """) == "t"
        with ThreadPoolExecutor(max_workers=5) as pool:
            outputs = list(pool.map(lambda _: cli(env, "operations:work").stdout, range(5)))
        # Under SKIP LOCKED a one-shot claimant can see no eligible unlocked row.
        # Drain after those transactions settle, then check every durable outcome.
        outputs.extend(cli(env, "operations:work", "--once").stdout.splitlines())
        workers = [json.loads(line)["assignment_id"] for line in outputs if line.strip()]
        assert len(workers) == 5 and set(workers) == {jobs[run_id] for run_id in [*nearby, independent]}
        assert len(network) == preceding + 3 and not trap
        assert all(row[2]["Host"] == f"{AUTHORITY}:{unaffected_port}" for row in network[-2:])
        assert pages(env, "input:acquisitions", independent)[0]["status"] == "preserved"
        for run_id in [first, *nearby]:
            status = reply(env, "operations:status", jobs[run_id])
            assert status["state"] == "waiting_provider" and status["demands"][0]["retry_failures"] == 0
            assert pages(env, "input:acquisitions", run_id)[0]["status"] == "pending"
        assert cli(env, "operations:work").stdout == ""
        assert sql("""
            SELECT count(*) FROM attempts t JOIN demands d ON d.id=t.demand_id
            JOIN acquisitions c ON c.assignment_id=d.assignment_id JOIN provider_cooldowns p
              ON d.available_at BETWEEN p.blocked_until AND p.blocked_until+interval '1 millisecond'
            WHERE t.outcome='provider_wait' AND d.retry_failures=0 AND d.result IS NULL
        """) == "5"
        rate_acquisition = False
        sql("""
            UPDATE provider_cooldowns SET blocked_until=clock_timestamp()-interval '1 second';
            UPDATE demands SET available_at=clock_timestamp()-interval '1 second' WHERE finished_at IS NULL;
        """)
        assert reply(env, "operations:work")["assignment_id"] == jobs[first]
        result, = pages(env, "input:acquisitions", first)
        assert result["status"] == "preserved"
        item = result["result"]["item"]["object_id"]
        archive = json.loads((object_path(vault, item) / "v1/content/item.json").read_text())
        asset, = archive["pins"]
        physical(vault, item, "v1")
        physical(vault, asset["object_id"], "v1")
        assert (object_path(vault, asset["object_id"]) / "v1/content/data.bin").read_bytes() == DATA
        assert sql(f"""
            SELECT string_agg(outcome,',' ORDER BY t.id) FROM attempts t JOIN demands d ON d.id=t.demand_id
            WHERE d.assignment_id='{jobs[first]}' GROUP BY d.id
        """) == "provider_wait,succeeded"
    print("Pinned HTTPS, live credential rotation/revocation, no redirects or proxy, and fenced HTTP acquisition: passed")
    print("Shared Retry-After, concurrent provider isolation, and same-Demand recovery to archived bytes: passed")


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    acceptance.BIN = parser.parse_args().fault_binary.resolve()
    with tempfile.TemporaryDirectory(prefix="plugin-http-", dir=PROJECT / ".local") as folder, database() as (url, sql):
        authority = Vault(Path(folder) / "vault", acceptance.BIN, url)
        with authority.authority():
            proof(Path(folder), authority, sql)
