"""A fake Stilebase for the setups test: the example settings, and decide/settle by path.

For the load cases (load.sh): GET /control?delay_ms=N&hang=0|1 sets how decides are answered (slow, or never within
a gate's time limit), GET /counts gives the decides answered by each gate's address, /control?reset=1 clears them.
"""

import json
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

with open("/settings.json") as f:
    SETTINGS = f.read().encode()

control = {"delay_ms": 0, "hang": False}
decides: Counter = Counter()
lock = threading.Lock()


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
        url = urlsplit(self.path)
        if url.path == "/control":
            query = parse_qs(url.query)
            with lock:
                if "delay_ms" in query:
                    control["delay_ms"] = int(query["delay_ms"][0])
                if "hang" in query:
                    control["hang"] = query["hang"][0] == "1"
                if "reset" in query:
                    decides.clear()
            self.send(json.dumps(control).encode())
        elif url.path == "/counts":
            with lock:
                self.send(json.dumps(dict(decides)).encode())
        else:
            self.send(SETTINGS)

    def do_POST(self) -> None:
        length = int(self.headers.get("content-length", 0))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.endswith("/decide"):
            with lock:
                delay, hang = control["delay_ms"], control["hang"]
            time.sleep(60 if hang else delay / 1000)
            with lock:
                decides[self.client_address[0]] += 1
            self.send(json.dumps(answer(body["request"]["path"], body.get("headers", []))).encode())
        else:
            self.send(json.dumps({"action": "pass", "response_headers": {"payment-response": "receipt"}}).encode())

    def log_message(self, *args) -> None:
        pass


class Server(ThreadingHTTPServer):
    request_queue_size = 4096  # never the bottleneck: the gates' calls at once under load
    daemon_threads = True


Server(("0.0.0.0", 9000), Handler).serve_forever()
