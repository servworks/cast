import functools
import http.client
import importlib.util
import json
import os
from pathlib import Path
import sys
import threading
from http.server import BaseHTTPRequestHandler, SimpleHTTPRequestHandler, ThreadingHTTPServer


ROOT = Path("/var/lib/publish-fixture")
ROOT.mkdir(exist_ok=True)
LOCK = threading.Lock()
EVENTS = []


def record(**event):
    with LOCK:
        EVENTS.append(event)


def fault(name):
    return (ROOT / name).exists()


class Proxy(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, body):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def forward(self):
        size = int(self.headers.get("Content-Length", "0"))
        port = self.server.server_port
        is_upload = self.path == "/_api/v1/upload-path"
        preamble_size = int(self.headers.get("X-Bank-Nar-Info-Preamble-Size", "0"))
        assert 0 <= preamble_size <= min(size, 1048576)
        prefix = self.rfile.read(preamble_size if is_upload else size)
        metadata = json.loads(prefix)
        event = {"kind": "upload" if is_upload else "missing", "port": port, "size": size, "metadata": metadata}
        remaining = size - len(prefix)
        rejected = fault("fail-target") or (is_upload and fault("delay-old") and metadata["store_path"].endswith("-cast-custom-delayed"))
        status = 413 if port == 8081 and size > 95_000_000 else 503 if rejected else None
        connection = None
        try:
            if status is None:
                connection = http.client.HTTPConnection("127.0.0.1", 8080, timeout=90)
                connection.putrequest(self.command, self.path)
                for name in ("Authorization", "Content-Length", "Content-Type"):
                    if name in self.headers:
                        connection.putheader(name, self.headers[name])
                if "X-Bank-Nar-Info-Preamble-Size" in self.headers:
                    connection.putheader("X-Attic-Nar-Info-Preamble-Size", self.headers["X-Bank-Nar-Info-Preamble-Size"])
                connection.endheaders()
                connection.send(prefix)
            while remaining:
                data = self.rfile.read(min(remaining, 65536))
                if not data:
                    raise ConnectionError("truncated request")
                remaining -= len(data)
                if connection:
                    connection.send(data)
            if connection:
                response = connection.getresponse()
                status, body = response.status, response.read(1048576)
                event["backend_status"] = status
                if status >= 400:
                    event["backend_error"] = body[:4096].decode(errors="replace")
                if is_upload and fault("fail-after-upload") and 200 <= status < 300:
                    (ROOT / "fail-after-upload").unlink(missing_ok=True)
                    status, body = 503, b"fixture lost upload acknowledgement"
            else:
                body = b"fixture rejected request"
            event["status"] = status
            record(**event)
            self.reply(status, body)
        finally:
            if connection:
                connection.close()

    do_POST = forward
    do_PUT = forward

    def log_message(self, *args):
        pass


class Upstream(SimpleHTTPRequestHandler):
    def do_HEAD(self):
        record(kind="head", path=self.path, leaked="Authorization" in self.headers)
        if fault("fail-upstream"):
            self.send_error(503, "fixture upstream failure")
        else:
            super().do_HEAD()

    def log_message(self, *args):
        pass


os.environ.update({
    "CACHE_DB": "/var/lib/atticd/server.db",
    "CACHE_UI_DB": str(ROOT / "ui.db"),
    "CACHE_PINS_FILE": str(ROOT / "pins.json"),
    "CACHE_PIN_TOKEN": "fixture-pin-token",
})
spec = importlib.util.spec_from_file_location("deployment_pins", sys.argv[1])
pins = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pins)


class Pins(pins.Handler):
    def do_PUT(self):
        if fault("fail-pin"):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            self.reply(503, "fixture pin failure")
        else:
            super().do_PUT()

    def reply(self, code, body, *args, **kwargs):
        if self.command == "PUT":
            record(kind="pin", path=self.path, status=code)
        super().reply(code, body, *args, **kwargs)


class State(BaseHTTPRequestHandler):
    def do_GET(self):
        with LOCK:
            body = json.dumps(EVENTS).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


for port, handler in [
    (8081, Proxy), (8082, Proxy),
    (8083, functools.partial(Upstream, directory="/srv/upstream")), (8084, Pins),
]:
    server = ThreadingHTTPServer(("0.0.0.0", port), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
ThreadingHTTPServer(("0.0.0.0", 8085), State).serve_forever()
