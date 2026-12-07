import collections
import functools
import http.server
import json
import sys
import threading


counts = collections.Counter()
lock = threading.Lock()


class Cache(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/counts":
            with lock:
                body = json.dumps(counts).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if self.path.startswith("/nar/"):
            with lock:
                counts[self.path] += 1
                attempt = counts[self.path]
            if self.path == "/nar/never.nar" or attempt == 1:
                self.send_error(503, "fixture transport failure")
                return
        super().do_GET()


http.server.ThreadingHTTPServer(
    ("0.0.0.0", 8082), functools.partial(Cache, directory=sys.argv[1])
).serve_forever()
