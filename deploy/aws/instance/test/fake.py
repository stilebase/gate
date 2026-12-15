"""The instance metadata service and the release downloads, for the instance script's test."""

import http.server
import os
import sys

ROOT = sys.argv[1]  # the test's work folder: target-lifecycle-state, releases/


class Handler(http.server.BaseHTTPRequestHandler):
    def reply(self, status: int, body: bytes) -> None:
        self.send_response(status)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_PUT(self) -> None:
        self.reply(200, b"token") if self.path == "/latest/api/token" else self.reply(404, b"")

    def do_GET(self) -> None:
        if self.headers.get("x-aws-ec2-metadata-token") == "token":
            if self.path == "/latest/meta-data/instance-id":
                return self.reply(200, b"i-0123456789abcdef0")
            if self.path == "/latest/meta-data/autoscaling/target-lifecycle-state":
                with open(os.path.join(ROOT, "target-lifecycle-state"), "rb") as f:
                    return self.reply(200, f.read().strip())
        if self.path.startswith("/releases/"):
            path = os.path.join(ROOT, self.path.lstrip("/"))
            if os.path.isfile(path):
                with open(path, "rb") as f:
                    return self.reply(200, f.read())
        self.reply(404, b"")

    def log_message(self, *args: object) -> None:
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", 8099), Handler).serve_forever()
