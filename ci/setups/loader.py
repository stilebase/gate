"""The load client for ci/setups/load.sh: agents' requests at a proxy, each answer sorted by where it came from.

Every path starts with /pay, which the fake Stilebase answers 402. So an answer is:
- asked: the gate asked Stilebase (402);
- unasked: the site's page through the gate, never asked (the site saw the gate: the breaker open, fail open);
- around: the site's page straight from the proxy, around the gate (the site saw the proxy's address);
- error: anything else (the proxy's own error, a reset, a timeout).

Usage: python loader.py --target nginx:80 --concurrency 200 --seconds 20 [--health stilebase-gate:8081]
       [--streams N] [--slow N]: N live-update streams, or N uploads trickling a byte a second, held open beside
Prints one JSON object: the totals, the slowest answers, and each second's (for the breaker case).
"""

import argparse
import asyncio
import json
import time
from collections import Counter, defaultdict

PROXIES = {"10.77.0.10", "10.77.0.11"}


async def one(host: str, port: int, path: str, timeout: float) -> tuple[str, float]:
    started = time.monotonic()
    try:
        reader, writer = await asyncio.wait_for(asyncio.open_connection(host, port), timeout)
        try:
            writer.write(
                f"GET {path} HTTP/1.1\r\nHost: shop.example.com\r\nUser-Agent: LoadAgent/1.0\r\n"
                f"Connection: close\r\n\r\n".encode()
            )
            await writer.drain()
            raw = await asyncio.wait_for(reader.read(-1), timeout)
        finally:
            writer.close()
    except asyncio.TimeoutError:
        return "error:timeout", time.monotonic() - started
    except OSError as e:
        return f"error:{type(e).__name__}", time.monotonic() - started
    took = time.monotonic() - started
    head = raw.split(b"\r\n\r\n", 1)[0].decode("latin-1").split("\r\n")
    if not head or len(head[0].split(" ")) < 2:
        return "error:empty", took
    status = head[0].split(" ")[1]
    headers = {}
    for line in head[1:]:
        name, _, value = line.partition(":")
        headers[name.strip().lower()] = value.strip()
    if status == "402":
        return "asked", took
    if status == "200" and "x-peer" in headers:
        return ("around" if headers["x-peer"] in PROXIES else "unasked"), took
    return f"error:{status}", took


async def health_watch(target: str, stop: asyncio.Event, out: Counter) -> None:
    host, port = target.rsplit(":", 1)
    while not stop.is_set():
        try:
            reader, writer = await asyncio.wait_for(asyncio.open_connection(host, int(port)), 3)
            writer.write(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            await writer.drain()
            raw = await asyncio.wait_for(reader.read(-1), 3)
            writer.close()
            out["200" if raw.startswith(b"HTTP/1.1 200") else "failing"] += 1
        except (OSError, asyncio.TimeoutError):
            out["failing"] += 1
        await asyncio.sleep(0.25)


async def hold_stream(host: str, port: int, n: int, stop: asyncio.Event, out: Counter) -> None:
    try:
        reader, writer = await asyncio.open_connection(host, port)
        writer.write(f"GET /stream-{n} HTTP/1.1\r\nHost: shop.example.com\r\nUser-Agent: Mozilla/5.0\r\n\r\n".encode())
        await writer.drain()
        got = await asyncio.wait_for(reader.read(256), 10)
        out["streaming" if b" 200 " in got.split(b"\r\n", 1)[0] else "stream_refused"] += 1
        while not stop.is_set():
            if not await asyncio.wait_for(reader.read(256), 10):
                break
        writer.close()
    except (OSError, asyncio.TimeoutError):
        out["stream_failed"] += 1


async def hold_upload(host: str, port: int, n: int, stop: asyncio.Event, out: Counter) -> None:
    try:
        reader, writer = await asyncio.open_connection(host, port)
        writer.write(
            f"POST /upload-{n} HTTP/1.1\r\nHost: shop.example.com\r\nUser-Agent: Mozilla/5.0\r\n"
            f"Content-Length: 1000000\r\n\r\n".encode()
        )
        await writer.drain()
        out["uploading"] += 1
        while not stop.is_set():
            writer.write(b"x")
            await writer.drain()
            await asyncio.sleep(1)
        writer.close()
    except OSError:
        out["upload_failed"] += 1


async def hold_read(host: str, port: int, path: str, pad_kb: int, rate: int, stop: asyncio.Event, out: Counter) -> None:
    """One request held in flight (load.sh): `pad_kb` KiB of headers, the answer read
    at `rate` bytes a second (0: never read)."""
    # in lines of 8 KiB at most: the gate takes 100 header lines
    upgrade = (
        "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        if path.startswith("/ws")
        else ""
    )
    pad = "".join(f"X-Pad-{i}: {'p' * min(8192, (pad_kb - i * 8) * 1024)}\r\n" for i in range((pad_kb + 7) // 8))
    try:
        reader, writer = await asyncio.open_connection(host, port)
        writer.write(f"GET {path} HTTP/1.1\r\nHost: shop.example.com\r\nUser-Agent: Mozilla/5.0\r\n{upgrade}{pad}\r\n".encode())
        await writer.drain()
        out["sent"] += 1
        head = b""
        got_head = False
        while not stop.is_set():
            if rate:
                try:
                    chunk = await asyncio.wait_for(reader.read(rate), 1)
                except asyncio.TimeoutError:
                    continue  # still open, nothing sent
                if not chunk:
                    out["ended"] += 1
                    break
                if not got_head:
                    head += chunk
                    if b"\r\n\r\n" in head:
                        got_head = True
                        # a WebSocket counts only when switched (101); any other answer apart
                        switched = head.startswith(b"HTTP/1.1 101 ")
                        out["answered" if switched or not path.startswith("/ws") else "not_switched"] += 1
            await asyncio.sleep(1)
        writer.close()
    except OSError:
        out["failed"] += 1


async def measure(args: argparse.Namespace) -> None:
    host, port = args.target.rsplit(":", 1)
    stop = asyncio.Event()
    out: Counter = Counter()
    tasks = [
        asyncio.create_task(hold_read(host, int(port), f"{args.path}-{n}", args.pad_kb, args.read_rate, stop, out))
        for n in range(args.hold)
    ]
    await asyncio.sleep(args.seconds)
    print(json.dumps(dict(out)), flush=True)
    stop.set()
    await asyncio.gather(*tasks)


async def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True)
    parser.add_argument("--concurrency", type=int, default=0)
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument("--timeout", type=float, default=150)
    parser.add_argument("--health")
    parser.add_argument("--tag", default="r")
    parser.add_argument("--streams", type=int, default=0)
    parser.add_argument("--slow", type=int, default=0)
    # held requests (load.sh): --hold N requests held in flight for --seconds
    parser.add_argument("--hold", type=int, default=0)
    parser.add_argument("--path", default="/big")
    parser.add_argument("--pad-kb", type=int, default=0)
    parser.add_argument("--read-rate", type=int, default=0)
    args = parser.parse_args()
    if args.hold:
        await measure(args)
        return
    host, port = args.target.rsplit(":", 1)
    totals: Counter = Counter()
    by_second: dict[int, Counter] = defaultdict(Counter)
    slowest_by_second: dict[int, float] = defaultdict(float)
    took_all: list[float] = []
    health: Counter = Counter()
    stop = asyncio.Event()
    start = time.monotonic()
    end = start + args.seconds
    n = 0

    async def worker() -> None:
        nonlocal n
        while time.monotonic() < end:
            n += 1
            sent_at = int(time.monotonic() - start)
            kind, took = await one(host, int(port), f"/pay-{args.tag}-{n}", args.timeout)
            totals[kind] += 1
            by_second[sent_at][kind] += 1
            slowest_by_second[sent_at] = max(slowest_by_second[sent_at], took)
            took_all.append(took)

    watching = asyncio.create_task(health_watch(args.health, stop, health)) if args.health else None
    held: Counter = Counter()
    holding = [asyncio.create_task(hold_stream(host, int(port), n, stop, held)) for n in range(args.streams)]
    holding += [asyncio.create_task(hold_upload(host, int(port), n, stop, held)) for n in range(args.slow)]
    if holding:
        await asyncio.sleep(3)  # all open before the requests measured
        start = time.monotonic()
        end = start + args.seconds
    await asyncio.gather(*(worker() for _ in range(args.concurrency)))
    stop.set()
    if watching:
        await watching
    for task in holding:
        task.cancel()
    took_all.sort()
    print(
        json.dumps(
            {
                "totals": dict(totals),
                "requests": len(took_all),
                "p50_s": round(took_all[len(took_all) // 2], 3) if took_all else None,
                "p99_s": round(took_all[int(len(took_all) * 0.99)], 3) if took_all else None,
                "max_s": round(took_all[-1], 3) if took_all else None,
                "health": dict(health),
                "held": dict(held),
                "seconds": {
                    s: {"kinds": dict(c), "slowest_s": round(slowest_by_second[s], 3)}
                    for s, c in sorted(by_second.items())
                },
            }
        )
    )


asyncio.run(main())
