"""A fake Stilebase for the setups test: the example settings, and decide/settle by path.

For the load cases (load.sh): GET /control?delay_ms=N&hang=0|1 sets how decides are answered (slow, or never within
a gate's time limit), GET /counts gives the decides answered by each gate's address, /control?reset=1 clears them.

One asyncio loop, never a thread a call: under load it must never be what's slow, or the gates' calls time out and
requests pass unasked because of the test, not the gate.
"""

import asyncio
import json
from collections import Counter
from urllib.parse import parse_qs, urlsplit

with open("/settings.json") as f:
    SETTINGS = f.read().encode()

control = {"delay_ms": 0, "hang": False}
decides: Counter = Counter()


def answer(path: str, headers: list) -> dict:
    paid = any(name.lower() in ("payment-signature", "x-payment") for name, _ in headers)
    if path.startswith("/pay"):
        return {"action": "respond", "status": 402, "headers": {"content-type": "text/plain"}, "body": "pay"}
    if path.startswith("/blocked"):
        return {"action": "respond", "status": 403, "headers": {"content-type": "text/plain"}, "body": "blocked"}
    if paid:
        return {"action": "pass", "settle_after": {"max_bytes": 100000}, "response_headers": {"x-gated": "1"}}
    return {"action": "pass", "response_headers": {"x-gated": "1"}}


async def handle(method: str, target: str, body: bytes, peer: str) -> bytes:
    url = urlsplit(target)
    if method == "GET":
        if url.path == "/control":
            query = parse_qs(url.query)
            if "delay_ms" in query:
                control["delay_ms"] = int(query["delay_ms"][0])
            if "hang" in query:
                control["hang"] = query["hang"][0] == "1"
            if "reset" in query:
                decides.clear()
            return json.dumps(control).encode()
        if url.path == "/counts":
            return json.dumps(dict(decides)).encode()
        return SETTINGS
    request = json.loads(body or b"{}")
    if url.path.endswith("/decide"):
        await asyncio.sleep(60 if control["hang"] else control["delay_ms"] / 1000)
        decides[peer] += 1
        return json.dumps(answer(request["request"]["path"], request.get("headers", []))).encode()
    return json.dumps({"action": "pass", "response_headers": {"payment-response": "receipt"}}).encode()


async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    peer = writer.get_extra_info("peername")[0]
    try:
        while True:
            line = await reader.readline()
            if not line:
                return
            method, target, _ = line.decode("latin-1").split(" ", 2)
            length, close = 0, False
            while True:
                header = await reader.readline()
                if header in (b"\r\n", b"\n", b""):
                    break
                name, _, value = header.decode("latin-1").partition(":")
                name, value = name.strip().lower(), value.strip()
                if name == "content-length":
                    length = int(value)
                elif name == "connection" and value.lower() == "close":
                    close = True
            body = await reader.readexactly(length) if length else b""
            out = await handle(method, target, body, peer)
            writer.write(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: "
                + str(len(out)).encode()
                + b"\r\n\r\n"
                + out
            )
            await writer.drain()
            if close:
                return
    except (ConnectionError, asyncio.IncompleteReadError, ValueError):
        return
    finally:
        writer.close()


async def main() -> None:
    server = await asyncio.start_server(serve, "0.0.0.0", 9000, backlog=4096, limit=1 << 20)
    async with server:
        await server.serve_forever()


asyncio.run(main())
