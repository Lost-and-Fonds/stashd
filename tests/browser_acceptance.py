"""Real Core HTTP, disposable PostgreSQL/Vault and imported browser smoke tests."""

import json
import os
import secrets
import socket
import subprocess
import tempfile
import time
from contextlib import contextmanager
from http.cookiejar import CookieJar
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import unquote
from urllib.request import HTTPCookieProcessor, Request, build_opener

from acceptance import BIN, PROJECT, application, cli, database, reply, snapshot


@contextmanager
def server(root, env):
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    base = f"http://127.0.0.1:{port}"
    env = dict(
        env, DATABASE_URL=env["DATABASE_URL"] + "?options=-c%20statement_timeout%3D5000"
    )
    with subprocess.Popen(
        [BIN, "serve", "--host", "127.0.0.1", "--port", str(port)],
        cwd=root,
        env=dict(
            env, APP_ENV="production", APP_URL=base, SESSION_SECURE_COOKIE="false"
        ),
    ) as process:
        try:
            for _ in range(100):
                assert process.poll() is None
                try:
                    build_opener().open(base + "/up", timeout=2).close()
                    break
                except URLError:
                    time.sleep(0.1)
            yield base
        finally:
            if process.poll() is None:
                process.terminate()


class Client:
    def __init__(self, base):
        self.base = base
        self.cookies = CookieJar()
        self.client = build_opener(HTTPCookieProcessor(self.cookies))
        self.examples = []

    def event(self):
        with self.client.open(
            Request(
                self.base + "/api/v1/events", headers={"Accept": "text/event-stream"}
            ),
            timeout=6,
        ) as response:
            assert response.headers.get_content_type() == "text/event-stream"
            assert "no-store" in response.headers["Cache-Control"]
            assert response.readline().strip().replace(b" ", b"") == b"event:update"
            assert response.readline().strip().replace(b" ", b"") == b"data:reconcile"
            self.examples.append(["/api/v1/events", 200, "reconcile"])

    def request(self, path, status=200, data=None, csrf=True, origin=None):
        headers = {"Accept": "application/json"}
        if data is not None:
            headers.update(
                {"Content-Type": "application/json", "Origin": origin or self.base}
            )
            if csrf:
                headers["X-XSRF-TOKEN"] = next(
                    unquote(c.value) for c in self.cookies if c.name == "XSRF-TOKEN"
                )
        req = Request(
            self.base + path,
            headers=headers,
            data=json.dumps(data).encode() if data is not None else None,
        )
        try:
            result = self.client.open(req, timeout=10)
        except HTTPError as e:
            result = e
        with result:
            assert result.status == status, (path, status, result.status)
            if not path.startswith("/api/"):
                return result.read()
            assert "no-store" in result.headers["Cache-Control"]
            if status == 204:
                self.examples.append([path, status, None])
                return
            body = result.read()
            assert (
                b"/tmp/" not in body
                and b"signed.example" not in body
                and b"private-secret" not in body
            )
            decoded = json.loads(body)
            if status >= 400:
                assert decoded["error"]["status"] == status
            self.examples.append([path, status, decoded])
            return decoded


def fixture(env, root):
    source = root / "private-source"
    source.mkdir()
    for i in range(27):
        (source / f"file-{i}").write_text(str(i))
    input_id = reply(env, "input:create", "filesystem", str(source))["id"]
    stash = reply(env, "stash:create", "Browser fixture")["id"]
    cli(env, "stash:input:attach", stash, input_id)
    reply(env, "stash:create", "Empty")
    run = reply(env, "input:discover", input_id)["run_id"]
    reply(env, "operations:work")
    rows = reply(env, "input:discoveries", run)["items"]
    assert len(rows) == 27
    uri = min(row["item_uri"] for row in rows)
    for key in [uri, "urn:example:independent"]:
        for n in [1, 2]:
            asset = reply(
                env,
                "asset:import",
                key,
                "source",
                "asset.bin",
                str(source / f"file-{n}"),
            )
            pins = [{k: asset[k] for k in ("object_id", "version")}]
            meta = {
                "title": f"<img onerror=alert(1)> version {n}",
                "raw": "https://signed.example/?private-secret",
            }
            reply(env, "item:commit", key, json.dumps(meta), json.dumps(pins))
    # Real independent discovery failure after publication: a missing upstream
    # must not take either preserved Item version out of the Vault.
    source.rename(root / "offline")
    failed = reply(env, "input:discover", input_id)["run_id"]
    cli(env, "operations:work", check=False)
    assert reply(env, "input:discovery", failed)["coverage"] is None
    return stash, uri, rows


def main():
    with tempfile.TemporaryDirectory() as temp, database() as (url, sql):
        root = Path(temp)
        (root / "public").symlink_to(PROJECT / "frontend/dist")
        vault = root / "vault"
        vault.mkdir(mode=0o700)
        env = dict(application(vault, url), APP_KEY=secrets.token_urlsafe(24))
        env["STASHD_BROWSER_VAULT"] = reply(env, "vault:init")["identifier"]
        cli(env, "migrate", "--force")
        password = secrets.token_urlsafe(24)
        credentials = {"username": "owner", "password": password}
        subprocess.run(
            [BIN, "browser:create-owner", "owner"],
            env=env,
            cwd=PROJECT,
            input=password,
            text=True,
            check=True,
        )
        stash, uri, rows = fixture(env, root)
        # Disposable-only hostile observation at the read boundary. The real
        # filesystem discovery above has no plugin metadata facets of its own.
        sql("""
            update discovery_items set observation = json_build_object(
                'id', 'untrusted', 'reference', 'https://signed.example/?private-secret',
                'metadata', json_build_array(
                    json_build_object('schema', 'urn:stashd:youtube:atom:1', 'json',
                        json_build_object('title', '<img onerror=alert(1)> observed',
                                          'extra', 'private-secret')::text),
                    json_build_object('schema', 'urn:example:unknown', 'json',
                        json_build_object('title', 'https://signed.example/?private-secret',
                                          'channel', '/tmp/private-secret')::text)))
            where source_id = (
                select source_id from catalogue_sources order by item_uri desc limit 1
            )
        """)
        with server(root, env) as base:
            c = Client(base)
            get = c.request
            login = "/api/v1/auth/login"
            for path in [
                "auth/me",
                "status",
                "events",
                "operations/" + stash,
                "stashes",
                "stashes/" + stash,
                "items/" + uri[9:],
                "vault",
            ]:
                get("/api/v1/" + path, 401)
            get("/api/v1/nothing", 404)
            for private in [
                "/.env",
                "/session-key",
                "/vault/objects/inventory.json",
                "/src/browser.rs",
            ]:
                get(private, 404)
            get("/login")
            get(login, 419, credentials, csrf=False)
            get(login, 403, credentials, origin="https://other.example")
            get(login, 401, dict(credentials, password="wrong"))
            assert (
                get(login, 200, credentials)
                == get("/api/v1/auth/me")
                == {"username": "owner"}
            )
            c.event()
            status = get("/api/v1/status")
            assert status["worker"] is None and status["operations"]
            op = status["operations"][0]
            assert not op["actions"]
            assert get("/api/v1/operations/" + op["job"]["id"])["operation"] == op
            command = {"action": "complete", "input": stash}
            get("/api/v1/work", 419, command, csrf=False)
            get("/api/v1/work", 403, command, origin="https://other.example")
            get("/api/v1/work", 503, command)
            get(
                "/api/v1/work",
                400,
                {"action": "acquire", "input": stash, "observations": []},
            )
            assert get("/api/v1/vault")["snapshot"]["state"] == "missing"
            assert get("/api/v1/items/" + uri[9:])["record"] is None
            get("/api/v1/auth/logout", 419, {}, csrf=False)
            assert get("/api/v1/auth/me")["username"] == "owner"
            report = reply(env, "vault:rebuild-projection")
            assert report["incidents"] == 0, report
            before = snapshot(vault), reply(env, "operations:summary")
            for path in [
                "stashes/no",
                "items/nonsense",
                "items/" + uri[9:] + "?version=0",
                "stashes?page=0",
                "vault?page=1&page=1",
                "vault?limit=10000",
            ]:
                get("/api/v1/" + path, 400)
            get("/api/v1/items/" + uri[9:] + "?version=v3", 404)
            get("/api/v1/stashes")
            first, second = [get(f"/api/v1/stashes/{stash}?page={n}") for n in (1, 2)]
            assert first["inputs"][0]["runs"][0]["state"] in (
                "failed",
                "retry_delayed",
            ), first["inputs"]
            assert (
                first["stash"]["known"] == 27
                and first["stash"]["preserved"] == 1
                and first["more"]
                and not second["more"]
            )
            assert {
                "urn:uuid:" + r["id"] for r in first["items"] + second["items"]
            } == {r["item_uri"] for r in rows}
            inventory = get("/api/v1/vault")["items"]
            assert len(inventory) == 2
            assert any(item["id"] == uri[9:] for item in inventory)
            for item in inventory:
                for v in ["v1", "v2"]:
                    detail = get("/api/v1/items/" + item["id"] + "?version=" + v)
                    assert (
                        detail["versions"] == ["v2", "v1"]
                        and detail["record"]["assets"][0]["version"] == v
                    )
            assert get("/api/v1/items/" + second["items"][0]["id"])["record"] is None
            facets = second["items"][-1]["observation"]["facets"]
            assert facets[0]["title"] == "<img onerror=alert(1)> observed"
            assert facets[1]["title"] is None and facets[1]["channel"] is None
            sql("update archive_snapshots set indexed_at=now()-interval '2 days'")
            assert get("/api/v1/vault")["snapshot"]["state"] == "stale"
            get("/api/v1/auth/logout", 204, {})
            get("/api/v1/auth/me", 401)
            get("/api/v1/events", 401)
            get("/api/v1/work", 401, command)
            subprocess.run(
                ["node", "contract/verify.mjs"],
                cwd=PROJECT / "frontend",
                input=json.dumps(c.examples),
                text=True,
                check=True,
            )
            subprocess.run(
                ["npm", "test"],
                cwd=PROJECT / "frontend",
                env=dict(
                    os.environ, STASHD_BASE_URL=base, STASHD_TEST_PASSWORD=password
                ),
                check=True,
            )
            assert before == (snapshot(vault), reply(env, "operations:summary"))
            print("Browser API passed", flush=True)


if __name__ == "__main__":
    main()
