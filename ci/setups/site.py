"""The site behind the gate for the setups test: counts every request it gets, by path."""

import base64
import hashlib
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import time
from threading import Lock
from urllib.parse import parse_qs, urlsplit

seen: Counter = Counter()
lock = Lock()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status: int, body: bytes) -> None:
        self.send_response(status)
        self.send_header("content-type", "text/plain")
        self.send_header("content-length", str(len(body)))
        self.send_header("x-site", "yes")
        # who connected: the gate's relay, or a proxy around the gate (the load cases tell them apart by it)
        self.send_header("x-peer", self.client_address[0])
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def handle_one(self) -> None:
        url = urlsplit(self.path)
        length = int(self.headers.get("content-length", 0))
        if length:
            self.rfile.read(length)
        if url.path == "/headers":
            names = ["x-real-ip", "x-forwarded-host", "forwarded", "true-client-ip", "x-forwarded-for"]
            self.reply(200, "|".join(f"{n}={self.headers.get(n, '')}" for n in names).encode())
            return
        if url.path.startswith("/stream"):
            # a live-updates stream (SSE): a line a second for 30 s
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            try:
                for n in range(30):
                    line = f"data: {n}\n\n".encode()
                    self.wfile.write(f"{len(line):x}\r\n".encode() + line + b"\r\n")
                    self.wfile.flush()
                    time.sleep(1)
                self.wfile.write(b"0\r\n\r\n")
            except OSError:
                pass
            return
        if url.path.startswith("/ws") and self.headers.get("upgrade", "").lower() == "websocket":
            # a WebSocket, switched and then held open (the memory measurement, measure.sh)
            accept = base64.b64encode(
                hashlib.sha1((self.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC11B85").encode()).digest()
            ).decode()
            self.send_response(101)
            self.send_header("upgrade", "websocket")
            self.send_header("connection", "Upgrade")
            self.send_header("sec-websocket-accept", accept)
            self.end_headers()
            self.wfile.flush()
            try:
                while self.rfile.read(1):
                    pass
            except OSError:
                pass
            self.close_connection = True
            return
        if url.path.startswith("/big"):
            # a 1 MB page, for the memory measurement (measure.sh): read slowly, it's what a gate holds
            self.reply(200, b"x" * 1_000_000)
            return
        if url.path == "/count":
            path = parse_qs(url.query).get("path", [""])[0]
            with lock:
                self.reply(200, str(seen[path]).encode())
            return
        with lock:
            seen[url.path] += 1
        if url.path == "/500":
            self.reply(500, b"the site failed")
        elif url.path == "/502":
            self.reply(502, b"the site's own 502")
        else:
            self.reply(200, b"the page")

    do_GET = do_HEAD = do_POST = do_PUT = do_DELETE = handle_one

    def log_message(self, *args) -> None:
        pass


class Server(ThreadingHTTPServer):
    request_queue_size = 4096
    daemon_threads = True


Server(("0.0.0.0", 3000), Handler).serve_forever()
