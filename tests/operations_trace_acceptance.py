"""Exercise Laravel's native OTLP exporter without a collector dependency."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import tempfile
from threading import Event, Thread
import time

import acceptance
from acceptance import application, cli, database, reply


def proof(root, url):
    bodies = []
    slow_request = Event()

    class Sink(BaseHTTPRequestHandler):
        def do_POST(self):
            payload = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path == "/slow":
                slow_request.set()
                time.sleep(1)
                self.send_response(503)
            else:
                assert self.path == "/v1/traces"
                bodies.append(payload)
                self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Sink) as server:
        serving = Thread(target=server.serve_forever)
        serving.start()
        try:
            env = application(root, url)
            cli(env, "migrate", "--force")
            reply(env, "vault:init")
            source = root.parent / "do-not-export-source-path"
            source.write_bytes(b"test payload")
            asset = reply(env, "asset:import", "urn:example:do-not-export-uri", "test",
                          "payload.bin", str(source))
            lock = root.parent / "host.lock"
            lock.touch()
            endpoint = f"http://127.0.0.1:{server.server_port}"
            settings = {**env, "OTEL_EXPORTER_OTLP_ENDPOINT": endpoint,
                        "STASHD_OPERATIONS_LOCK": str(lock),
                        "OTEL_EXPORTER_OTLP_TIMEOUT": "200"}
            for export in (settings, {
                **settings, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT": f"{endpoint}/slow",
                "OTEL_BSP_MAX_QUEUE_SIZE": "4", "OTEL_BSP_MAX_EXPORT_BATCH_SIZE": "2",
            }):
                assignment = reply(env, "vault:request-inspection", asset["object_id"])["assignment_id"]
                assert reply(export, "operations:work", "--concurrency", "1")["assignment_id"] == assignment
                assert reply(env, "operations:status", assignment)["state"] == "completed"
            trace = b"".join(bodies)
            assert slow_request.is_set()
            assert b"operations.attempt" in trace and b"operations.activity" in trace
            assert b"operations.capacity.adjustment" in trace
            assert b"elapsed_micros" in trace and b"Fixity" in trace
            assert b"do-not-export" not in trace and str(root).encode() not in trace
            assert url.encode() not in trace
        finally:
            server.shutdown()
            serving.join()
    print("Native trace export, field redaction and durable completion during exporter failure: passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="build with --features opentelemetry")
    args = parser.parse_args()
    acceptance.BIN = args.binary.resolve(strict=True)
    local = acceptance.PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="otel-", dir=local.resolve()) as folder, database() as (url, _):
        root = Path(folder) / "vault"
        root.mkdir()
        proof(root, url)
