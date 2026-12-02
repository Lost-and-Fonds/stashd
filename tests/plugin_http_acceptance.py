"""Exercise real host-mediated HTTPS with server, PostgreSQL and Vault witnesses."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import shutil
import ssl
import tempfile
from threading import Thread

from acceptance import PROJECT, application, cli, database, reply, run, snapshot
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


def proof(workspace, db, sql):
    network, trap = [], []
    store, vault, grants, package = [workspace / name for name in ("store", "vault", "grants", "peer")]
    for directory in (store, vault, grants, package):
        directory.mkdir(mode=0o700)
    env = {**application(vault, db), "STASHD_PLUGIN_ROOT": str(store),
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
    reply(env, "vault:init")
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

    with listener(Trap) as trap_port, listener(Server, tls) as port:
        origin = f"https://{AUTHORITY}:{port}"
        policy_values = {"origin": origin, "address": "127.0.0.1", "ca_pem": ca,
                         "credential": {"slot": "session", "id": "fixture-reference"}}
        env.update(HTTPS_PROXY=f"http://127.0.0.1:{trap_port}", HTTP_PROXY=f"http://127.0.0.1:{trap_port}")

        def call(mode, method="resolve", component="input", pin=revision):
            return ("input:external", "http-peer", pin, component, method, f"{mode}|{origin}")

        assert reply(env, *call("no-config", "can-resolve"))["result"] is True
        reject(env, "Unexpected or excessive RPC capability call", *call("probe-http", "can-resolve"))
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

        def staged(mode):
            source = f"{mode}|{origin}"
            input_id = reply(env, "input:create-external", "http-peer", revision, "input", source)["id"]
            receipt = reply(env, "input:discover", input_id)
            reply(env, "operations:work")
            run_id = receipt["run_id"]
            assert sql(f"SELECT coverage->>'kind' FROM discovery_runs WHERE id='{run_id}'") == "exhaustive"
            assert len(pages(env, "input:discoveries", run_id)) == 1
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
        before = snapshot(vault)
        refused = staged("consumed")
        row, = pages(env, "input:acquisitions", refused)
        assert row["error"] == "Unknown or dropped staging resource" and snapshot(vault) == before
        assert [path for _, path, _, _ in network[8:]] == ["/data", "/data", "/data", "/upload"] * 2
        observed = [headers for method, _, headers, _ in network if method == "PROPFIND"]
        assert len(observed) == 2 and all(
            headers.get_all("X-Repeat") == ["one", "two"] and headers["Range"] == "bytes=0-5003"
            and headers["If-Match"] == '"fixture"' and headers["Host"] == f"{AUTHORITY}:{port}"
            for headers in observed
        )
        assert [data for method, _, _, data in network if method == "POST"] == [b"\xff\x80"] * 2
        assert not trap
    print("Pinned HTTPS, live credential rotation/revocation, no redirects or proxy, and fenced HTTP acquisition: passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="plugin-http-", dir=PROJECT / ".local") as folder:
        with database() as (url, sql):
            proof(Path(folder), url, sql)
