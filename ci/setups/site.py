"""The site behind the gate for the setups test: counts every request it gets, by path."""

from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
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
