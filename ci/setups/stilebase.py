"""A fake Stilebase for the setups test: the example settings, and decide/settle by path."""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

with open("/settings.json") as f:
    SETTINGS = f.read().encode()


def answer(path: str, headers: list) -> dict:
    paid = any(name.lower() in ("payment-signature", "x-payment") for name, _ in headers)
    if path.startswith("/pay"):
        return {"action": "respond", "status": 402, "headers": {"content-type": "text/plain"}, "body": "pay"}
    if path.startswith("/blocked"):
        return {"action": "respond", "status": 403, "headers": {"content-type": "text/plain"}, "body": "blocked"}
    if paid:
        return {"action": "pass", "settle_after": {"max_bytes": 100000}, "response_headers": {"x-gated": "1"}}
    return {"action": "pass", "response_headers": {"x-gated": "1"}}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def send(self, body: bytes) -> None:
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        self.send(SETTINGS)

    def do_POST(self) -> None:
        length = int(self.headers.get("content-length", 0))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.endswith("/decide"):
            self.send(json.dumps(answer(body["request"]["path"], body.get("headers", []))).encode())
        else:
            self.send(json.dumps({"action": "pass", "response_headers": {"payment-response": "receipt"}}).encode())

    def log_message(self, *args) -> None:
        pass


ThreadingHTTPServer(("0.0.0.0", 9000), Handler).serve_forever()
