#!/usr/bin/env python3
"""Soak test: r7 and its tailer under mixed traffic, faults and reloads, for hours or days.

    soak/soak.py                       # 24 hours on ghcr.io/ethlo/r7:main
    soak/soak.py --image ghcr.io/ethlo/r7:1.0.0-beta.6 --duration 72h
    soak/soak.py --duration 20m --cycle 2m    # is everything in place?

Needs Docker and Python 3.11 on Linux, and no root. Everything listens on loopback, on free ports.
Ctrl-C ends it early, with the report for the time it ran.

It runs in cycles: load, then quiet. Load is where a gateway leaks; quiet is where a leak shows, as
everything a request held must be gone. After each quiet period:

  - no client connection and no request is left, and the gateway has the sockets it started with;
  - every exchange that the upstream saw or that a client got an answer to is in the tailer's
    output, once, with the status and the size the client saw, and nothing else is;
  - the least memory each process held in the cycle is recorded, and must stop growing over the run.
    The least, as the tailer's moves by 15 MB with where it is in a file; a leak lifts the floor.
"""

import argparse
import asyncio
import base64
import collections
import csv
import hashlib
import json
import os
import random
import re
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import time
import traceback
from datetime import datetime
from pathlib import Path

IDLE = 10           # server.idle_timeout, seconds: how soon the gateway gives up on a silent client
READ = 3            # upstream.timeouts.read
SETTLE = 15         # quiet time after the last exchange before the measurement: pools and threads expire
DRAIN = 180         # how long a quiet period may take to become quiet
GROWTH_KB = 4096    # memory growth that fails the run, if it is also more than GROWTH_SHARE
GROWTH_SHARE = 0.10
MIN_FREE = 5 << 30  # bytes free on the disk of the results, below which the run ends
MIN_CYCLES = 12     # fewer measurements than this say nothing about growth

# What every body is a prefix of. It compresses, as real text does, so that days of it fit a disk
TEXT = b"".join(b'{"line":%d,"sku":"AB-%d","title":"Wool socks","price":129.0}\n' % (i, i * 7919 % 10007)
                for i in range(130_000))
SIZES = {"small": 2_000, "page": 8_000, "mid": 100_000, "big": 6_000_000, "slow": 2_000, "cut": 50_000}
POSTS = (300, 1_000, 60_000)

ROUTES = """\
# generation {generation}
filters:
  - SimpleMetrics
  - AddCorrelationId
upstream:
  targets:
    - url: http://127.0.0.1:{upstream}
  timeouts: {{read: {read}s}}
unrouted:
  journal: {{request: {{level: HEADERS}}, response: {{level: METADATA}}}}
routes:
  - id: generation
    match: [{{Path: {{path: /generation}}}}]
    filters: [{{ReturnResponse: {{status: 200, body: "{generation}"}}}}]
  - id: full
    match: [{{PathPrefix: {{prefix: /full}}}}]
    filters:
      - SetRequestHeader: {{name: X-Soak, value: "{generation}"}}
      - SetResponseHeader: {{name: X-Frame-Options, value: DENY}}
    journal: {{request: {{level: FULL}}, response: {{level: FULL}}}}
  - id: meta
    match: [{{PathPrefix: {{prefix: /meta}}}}]
    journal: {{request: {{level: METADATA}}, response: {{level: METADATA}}}}
  - id: limited
    match: [{{PathPrefix: {{prefix: /limited}}}}]
    filters: [{{RateLimiter: {{capacity: 2, refill_tokens: 1, refill_period: 1m, max_buckets: 1000}}}}]
    journal: {{request: {{level: HEADERS}}, response: {{level: HEADERS}}}}
  - id: auth
    match: [{{PathPrefix: {{prefix: /auth}}}}]
    filters: [{{BasicAuth: {{users: ["alice:$2y$04$AsEmuDaPRbhrusg7umS7.uTETPid/I.NLn1aoR7Q2absOf0.cY1WS"]}}}}]
    journal: {{request: {{level: HEADERS}}, response: {{level: HEADERS}}}}
"""

SERVER = """\
server: {{host: 127.0.0.1, port: {port}, idle_timeout: {idle}s}}
management: {{host: 127.0.0.1, port: {management}}}
limits: {{trusted_proxies: [127.0.0.0/8], max_entity_size: 10MB}}
proxy: {{ttl: 5s}}
storage:
  work_dir: /journals
  shard_count: 2
  shard_size: 8MB          # small, so that segments are sealed and deleted all the time
  retention: {{tailers: [/checkpoints], min_age: 1m}}
  journal_security: {{fingerprint_key: only-for-the-soak-test-no-real-traffic}}
"""

# A line waits for nothing; the WARC files are short so that this script can throw them away
TAILER = "warc: {max_file_age: 1m}\n"


class Failed(Exception):
    """An exchange that did not go as it had to."""


def seconds(text):
    match = re.fullmatch(r"(\d+)([smhd])", text)
    if not match:
        raise argparse.ArgumentTypeError("a number and s, m, h or d, such as 90m")
    return int(match[1]) * {"s": 1, "m": 60, "h": 3600, "d": 86400}[match[2]]


def free_ports(count):
    held = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [s.getsockname()[1] for s in held]
    for s in held:
        s.close()
    return ports


def reset_on_close(s):
    """Closing it sends a TCP reset, not an orderly end."""
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))


async def head(reader):
    """The start line, and the headers by lower-case name; None at the end of the connection."""
    try:
        raw = await reader.readuntil(b"\r\n\r\n")
    except asyncio.IncompleteReadError as e:
        if e.partial:
            raise Failed("the connection ended inside a head") from e
        return None, None
    first, *lines = raw[:-4].decode("latin-1").split("\r\n")
    return first, {n.lower(): v.strip() for n, v in (line.split(":", 1) for line in lines)}


async def body(reader, headers):
    if headers.get("transfer-encoding") == "chunked":
        parts = []
        while size := int(await reader.readline(), 16):
            parts.append((await reader.readexactly(size + 2))[:-2])
        await reader.readline()
        return b"".join(parts)
    return await reader.readexactly(int(headers.get("content-length", 0)))


# --- The upstream -----------------------------------------------------------------------------------

class Upstream:
    def __init__(self, book):
        self.book = book

    async def serve(self, reader, writer):
        try:
            while True:
                first, headers = await head(reader)
                if first is None:
                    return
                kind, number = first.split(" ")[1].split("/")[-2:]
                self.book.upstream_saw(int(number))
                if not await self.answer(kind, headers, reader, writer):
                    return
        except (OSError, Failed, asyncio.IncompleteReadError, ValueError):
            pass    # r7 closes a connection mid-exchange when its client leaves
        finally:
            writer.close()

    async def answer(self, kind, headers, reader, writer):
        if kind == "ws":
            accept = base64.b64encode(hashlib.sha1(
                (headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
            writer.write(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
                         b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
            while data := await reader.read(65536):
                writer.write(data)
                await writer.drain()
            return False
        sent = await body(reader, headers)
        if kind == "reset":
            reset_on_close(writer.get_extra_info("socket"))
            writer.transport.abort()
            return False
        if kind == "hang":
            await asyncio.sleep(READ + 2)
            return False
        if kind == "post":
            ok = TEXT.startswith(sent) and len(sent) == int(headers["x-length"])
            status = b"201 Created" if ok else b"500 Request body changed"
            writer.write(b"HTTP/1.1 " + status + b"\r\nContent-Length: 2\r\n\r\nok")
        elif kind == "page":
            page = TEXT[:SIZES[kind]]
            writer.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/html\r\n\r\n")
            for start in range(0, len(page), 3000):
                chunk = page[start:start + 3000]
                writer.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
            writer.write(b"0\r\n\r\n")
        else:
            if kind == "slow":
                await asyncio.sleep(random.uniform(0.5, 2))
            size = SIZES[kind]
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % size)
            if kind == "cut":
                writer.write(TEXT[:size // 2])
                await writer.drain()
                return False
            writer.write(memoryview(TEXT)[:size])
        await writer.drain()
        return True


# --- What must be in the journal ---------------------------------------------------------------------

class Book:
    """Every exchange of the current cycle, by number: what is known of it, and whether the tailer
    has delivered it. Emptied when the cycle's last exchange is accounted for."""

    def __init__(self, problem):
        self.problem = problem
        self.first = self.next = 1
        self.must, self.expected, self.lines = set(), {}, {}
        self.delivered = 0
        self.incomplete = collections.Counter()

    def number(self):
        self.next += 1
        return self.next - 1

    def upstream_saw(self, number):
        if number not in self.lines:
            self.must.add(number)

    def answered(self, number, status, size):
        """The client has the whole answer: the record must agree with it."""
        if number in self.lines:
            self.compare(number, self.lines[number], (status, size))
        else:
            self.must.add(number)
            self.expected[number] = status, size

    def line(self, text):
        try:
            record = json.loads(text)
            number = int(record["client_request"]["path"].rsplit("/", 1)[1])
        except (ValueError, KeyError, IndexError):
            return self.problem("journal", f"a line that is no exchange of this test: {text[:200]!r}")
        self.delivered += 1
        if not self.first <= number < self.next or number in self.lines:
            return self.problem("journal", f"exchange {number} delivered again, or never sent")
        answer = record["client_response"]
        if "incomplete" in record:
            self.incomplete[record["incomplete"]] += 1
            if record["incomplete"] in ("TIMED_OUT", "CAPACITY_EVICTED", "NO_START_EVENT"):
                self.problem("journal", f"exchange {number} is {record['incomplete']}")
        if "observed_checksum" in record["client_request"] or "observed_checksum" in answer:
            self.problem("journal", f"exchange {number}: the body read back is not the body written")
        got = answer.get("status"), answer.get("body_bytes", 0)
        self.lines[number] = got
        self.must.discard(number)
        if number in self.expected:
            self.compare(number, got, self.expected.pop(number))

    def compare(self, number, recorded, seen):
        # A tunnel's bytes are not a body
        if recorded[0] != seen[0] or (seen[1] is not None and recorded[1] != seen[1]):
            self.problem("journal", f"exchange {number} recorded as {recorded}, the client saw {seen}")

    def close(self):
        if self.must:
            self.problem("journal", f"{len(self.must)} exchanges missing, such as {sorted(self.must)[:5]}")
        self.first = self.next
        self.must, self.expected, self.lines = set(), {}, {}


# --- The clients ---------------------------------------------------------------------------------------

class Clients:
    def __init__(self, port, rate, book, problem):
        self.port, self.rate, self.book, self.problem = port, rate, book, problem
        self.loading = False
        self.done = collections.Counter()
        self.latencies = []

    async def load(self, until):
        """All kinds of clients at once; back when the last of them has gone."""
        self.loading, self.latencies = True, []
        steady = 32
        kinds = [(self.steady, steady)] + [(k, 4) for k in (
            self.leaves_early, self.leaves_in_body, self.leaves_in_answer, self.slow_reader,
            self.never_reads, self.half_a_head, self.websocket, self.upstream_fails, self.many_addresses)]
        tasks = [asyncio.create_task(self.repeat(kind, self.rate / steady if kind == self.steady else 1))
                 for kind, count in kinds for _ in range(count)]
        await until
        self.loading = False
        await asyncio.gather(*tasks)

    async def repeat(self, kind, rate):
        """`kind` again and again, `rate` times a second at most; steady() counts its own."""
        await asyncio.sleep(random.random() / rate)
        while self.loading:
            begun = time.monotonic()
            try:
                await (kind(rate) if kind == self.steady else asyncio.wait_for(kind(), 120))
                self.done[kind.__name__] += 1
            except (Failed, OSError, asyncio.IncompleteReadError, TimeoutError, ValueError) as e:
                self.problem("traffic", f"{kind.__name__}: {type(e).__name__} {e}")
                await asyncio.sleep(1)
            if kind != self.steady:
                await asyncio.sleep(max(0, 1 / rate - (time.monotonic() - begun)))

    def request(self, path, number, extra="", method="GET"):
        return (f"{method} {path}/{number} HTTP/1.1\r\nHost: soak.example.com\r\nUser-Agent: soak/1\r\n"
                f"Accept: */*\r\nCookie: session=secret-{number}\r\nX-Forwarded-For: 203.0.113.{number % 250}\r\n"
                f"{extra}\r\n").encode()

    async def exchange(self, reader, writer, path, extra="", method="GET", content=b"", expect=(200,), size=None):
        number = self.book.number()
        writer.write(self.request(path, number, extra, method) + content)
        async with asyncio.timeout(60):
            first, headers = await head(reader)
            if first is None:
                raise Failed(f"{path}: closed without an answer")
            got = await body(reader, headers)
        status = int(first.split(" ")[1])
        self.book.answered(number, status, len(got))
        if status not in expect:
            raise Failed(f"{path}: {status}, expected {expect}")
        if size is not None and got != TEXT[:size]:
            raise Failed(f"{path}: {len(got)} bytes are not the {size} the upstream sent")
        return headers

    async def steady(self, rate):
        """A well-behaved client: some requests on one connection, then a new one."""
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        try:
            for _ in range(random.randint(1, 200)):
                if not self.loading:
                    return
                begun = time.monotonic()
                route = random.choice(("/full", "/meta"))
                kind = random.choices(("small", "page", "post", "chunked", "mid", "slow", "none", "auth"),
                                      (40, 25, 15, 5, 3, 1, 1, 1))[0]
                if kind in ("post", "chunked"):
                    size = random.choice(POSTS)
                    data = TEXT[:size]
                    if kind == "post":
                        extra = f"X-Length: {size}\r\nContent-Length: {size}\r\n"
                    else:
                        extra = f"X-Length: {size}\r\nTransfer-Encoding: chunked\r\n"
                        data = b"".join(b"%x\r\n%s\r\n" % (len(c), c) for c in
                                        (data[i:i + 7000] for i in range(0, size, 7000))) + b"0\r\n\r\n"
                    await self.exchange(reader, writer, route + "/post", extra, "POST", data, (201,))
                elif kind == "none":
                    await self.exchange(reader, writer, "/nothing/here", expect=(404,))
                elif kind == "auth":
                    wrong = "Authorization: Basic YWxpY2U6d3Jvbmc=\r\n"
                    # 503 when all bcrypt slots are taken, as documented
                    await self.exchange(reader, writer, "/auth/small", wrong, expect=(401, 503))
                else:
                    await self.exchange(reader, writer, f"{route}/{kind}", size=SIZES[kind])
                    if kind == "small":
                        self.latencies.append(time.monotonic() - begun)
                self.done["exchanges"] += 1
                await asyncio.sleep(max(0, random.uniform(0.5, 1.5) / rate - (time.monotonic() - begun)))
        finally:
            writer.close()

    # What follows talks through bare sockets, to say exactly when to read and how to leave

    async def connect(self, receive_buffer=None):
        s = socket.socket()
        s.setblocking(False)
        if receive_buffer:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, receive_buffer)
        await asyncio.get_running_loop().sock_connect(s, ("127.0.0.1", self.port))
        return s

    def leave(self, s):
        """Half of them politely, half with a reset."""
        if random.random() < 0.5:
            reset_on_close(s)
        s.close()

    async def leaves_early(self):
        """Gone before the upstream has answered."""
        s = await self.connect()
        try:
            await asyncio.get_running_loop().sock_sendall(s, self.request("/full/slow", self.book.number()))
            await asyncio.sleep(random.uniform(0, 0.5))
        finally:
            self.leave(s)

    async def leaves_in_body(self):
        """Gone halfway through its own request body."""
        s = await self.connect()
        try:
            extra = "X-Length: 60000\r\nContent-Length: 60000\r\n"
            data = self.request("/full/post", self.book.number(), extra, "POST") + TEXT[:random.randint(0, 50_000)]
            await asyncio.get_running_loop().sock_sendall(s, data)
            await asyncio.sleep(random.uniform(0, 0.2))
        finally:
            self.leave(s)

    async def leaves_in_answer(self):
        """Gone after part of a large answer."""
        s = await self.connect(65536)
        try:
            loop = asyncio.get_running_loop()
            await loop.sock_sendall(s, self.request(random.choice(("/full/big", "/meta/big")), self.book.number()))
            for _ in range(random.randint(1, 10)):
                await loop.sock_recv(s, 65536)
        finally:
            self.leave(s)

    async def slow_reader(self):
        """Takes a large answer slowly, for longer than the idle timeout, and must get all of it."""
        s = await self.connect(65536)
        try:
            loop, number, got = asyncio.get_running_loop(), self.book.number(), b""
            await loop.sock_sendall(s, self.request("/meta/big", number, "Connection: close\r\n"))
            pause, parts = (IDLE + 5) / (SIZES["big"] / 65536), []
            while part := await loop.sock_recv(s, 65536):
                parts.append(part)
                await asyncio.sleep(pause)
            top, _, got = b"".join(parts).partition(b"\r\n\r\n")
            if got != TEXT[:SIZES["big"]]:
                raise Failed(f"{len(got)} bytes of {SIZES['big']}: {top[:40]}")
            self.book.answered(number, 200, len(got))
        finally:
            s.close()

    async def never_reads(self):
        """Asks for a large answer and takes none of it: the gateway must let go of it."""
        s = await self.connect(4096)
        try:
            loop = asyncio.get_running_loop()
            await loop.sock_sendall(s, self.request("/full/big", self.book.number()))
            await asyncio.sleep(IDLE * 2)
            size = 0
            try:
                while part := await asyncio.wait_for(loop.sock_recv(s, 1 << 20), 5):
                    size += len(part)
            except ConnectionResetError:
                pass
            except TimeoutError:
                raise Failed("still connected after twice the idle timeout") from None
            if size >= SIZES["big"]:
                raise Failed("got the whole answer after twice the idle timeout")
        finally:
            s.close()

    async def half_a_head(self):
        """Never finishes its request head: the gateway must close it."""
        s = await self.connect()
        try:
            loop = asyncio.get_running_loop()
            await loop.sock_sendall(s, b"GET /full/small/0 HTTP/1.1\r\nHost: soak.exa")
            try:
                while await asyncio.wait_for(loop.sock_recv(s, 4096), IDLE + 5):
                    pass
            except ConnectionResetError:
                pass
        finally:
            s.close()

    async def websocket(self):
        """An echo tunnel, closed by the client or left to the idle timeout."""
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        try:
            number, nonce = self.book.number(), base64.b64encode(os.urandom(16)).decode()
            writer.write(self.request("/full/ws", number, "Connection: Upgrade\r\nUpgrade: websocket\r\n"
                                      f"Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {nonce}\r\n"))
            first, _ = await head(reader)
            if first is None or " 101 " not in first:
                raise Failed(f"not upgraded: {first}")
            for _ in range(random.randint(1, 20)):
                data = TEXT[:random.randint(1, 20_000)]
                writer.write(data)
                if await reader.readexactly(len(data)) != data:
                    raise Failed("the tunnel changed what it carried")
                await asyncio.sleep(0.1)
            if random.random() < 0.3 and await asyncio.wait_for(reader.read(1), IDLE + 5):
                raise Failed("the tunnel carried what nobody sent")
            self.book.answered(number, 101, None)
        finally:
            writer.close()

    async def upstream_fails(self):
        """The upstream resets, falls silent, or breaks its answer off."""
        kind = random.choice(("reset", "hang", "cut"))
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        try:
            try:
                await self.exchange(reader, writer, f"/full/{kind}", expect=(502, 504))
            except asyncio.IncompleteReadError:
                if kind != "cut":
                    raise
        finally:
            writer.close()

    async def many_addresses(self):
        """A new client address for every request, each with a rate limit of its own."""
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        try:
            for _ in range(20):
                address = ".".join(str(random.randint(1, 223)) for _ in range(4))
                number = self.book.number()
                writer.write((f"GET /limited/small/{number} HTTP/1.1\r\nHost: soak.example.com\r\n"
                              f"X-Forwarded-For: {address}\r\n\r\n").encode())
                first, headers = await head(reader)
                got = await body(reader, headers)
                status = int(first.split(" ")[1])
                self.book.answered(number, status, len(got))
                if status != 200:
                    raise Failed(f"{status} for a new client")
        finally:
            writer.close()


# --- The run ------------------------------------------------------------------------------------------

class Soak:
    def __init__(self, args):
        self.args = args
        self.dir = Path(args.results or Path(__file__).parent / "results" /
                        datetime.now().strftime("%Y%m%d-%H%M%S")).resolve()
        self.port, self.management, upstream = free_ports(3)
        self.upstream_port = upstream
        self.problems, self.examples = collections.Counter(), {}
        self.book = Book(self.problem)
        self.clients = Clients(self.port, args.rate, self.book, self.problem)
        self.cycles = []
        self.generation = 0
        self.reloads = 0
        self.names = [f"r7-soak-{part}-{os.getpid()}" for part in ("gateway", "tailer")]
        self.image = ""
        self.pids = []
        self.floors = [float("inf")] * 2     # the least each process held in this cycle
        self.stopping = asyncio.Event()

    def problem(self, kind, text):
        self.problems[kind] += 1
        if self.problems[kind] <= 20:
            self.examples.setdefault(kind, []).append(f"{datetime.now():%F %T} {text}")
            print(f"PROBLEM {kind}: {text}", flush=True)

    # Containers

    def docker(self, *arguments):
        done = subprocess.run(["docker", *arguments], capture_output=True, text=True)
        if done.returncode:
            raise SystemExit(f"docker {arguments[0]}: {done.stderr.strip()}")
        return done.stdout.strip()

    def start(self):
        for name in ("config", "tailer", "journals", "checkpoints", "warc"):
            (self.dir / name).mkdir(parents=True)
        self.write_routes()
        (self.dir / "config/server.yaml").write_text(
            SERVER.format(port=self.port, management=self.management, idle=IDLE))
        (self.dir / "tailer/tailer.yaml").write_text(TAILER)
        self.image = self.docker("image", "inspect", "-f", "{{.Id}} {{.RepoDigests}}", self.args.image)
        common = ["--network", "host", "--user", f"{os.getuid()}:{os.getgid()}",
                  "--memory", "256m", "--memory-swap", "256m", "--cpus", str(self.args.cpus)]
        self.docker("run", "-d", "--name", self.names[0], *common, "--log-opt", "max-size=100m",
                    "-v", f"{self.dir}/config:/app/config:ro", "-v", f"{self.dir}/journals:/journals",
                    "-v", f"{self.dir}/checkpoints:/checkpoints:ro", self.args.image)
        # Its lines are read from its standard output, not from a log that would grow with them
        self.tailer = subprocess.Popen(
            ["docker", "run", "--name", self.names[1], "--log-driver", "none", *common,
             "-v", f"{self.dir}/tailer:/app/config:ro", "-v", f"{self.dir}/journals:/journals:ro",
             "-v", f"{self.dir}/checkpoints:/checkpoints", "-v", f"{self.dir}/warc:/warc", self.args.image, "tail"],
            stdout=subprocess.PIPE, stderr=open(self.dir / "tailer.log", "wb"), start_new_session=True)

    async def started(self):
        for _ in range(150):
            await asyncio.sleep(0.2)
            try:
                self.pids = [int(self.docker("inspect", "-f", "{{.State.Pid}}", n)) for n in self.names]
                if all(self.pids) and await self.metrics():
                    return
            except (OSError, SystemExit):
                pass
        raise SystemExit("not started:\n" + self.docker("logs", "--tail", "20", self.names[0]))

    async def read_lines(self):
        reader = asyncio.StreamReader(limit=1 << 24)
        loop = asyncio.get_running_loop()
        await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), self.tailer.stdout)
        while text := await reader.readline():
            self.book.line(text)
        if not self.stopping.is_set():
            self.problem("process", "the tailer ended")
            self.stopping.set()

    # Reloads

    def write_routes(self, valid=True):
        """Replaced by a rename, as the docs say, so that half a file is never seen."""
        self.generation += valid
        # -1 would be seen to answer, were the broken file loaded
        text = ROUTES.format(generation=self.generation if valid else -1, upstream=self.upstream_port, read=READ)
        new = self.dir / "config/routes.yaml.new"
        new.write_text(text if valid else text + "  - id: broken\n")
        new.rename(self.dir / "config/routes.yaml")

    async def guarded(self, task):
        """A task of this script that fails is a check no longer made: the run cannot pass."""
        try:
            await task
        except Exception as e:
            self.problem("script", f"{task.__name__} ended: {type(e).__name__} {e}")
            self.stopping.set()

    async def reload(self):
        while True:
            await asyncio.sleep(random.uniform(0.5, 1.5) * self.args.reload)
            if random.random() < 0.2:
                self.write_routes(valid=False)
                await asyncio.sleep(5)
                if await self.live() != self.generation:
                    self.problem("reload", "a broken routes.yaml did not leave the routes as they were")
            self.write_routes()
            for _ in range(20):
                await asyncio.sleep(0.5)
                if await self.live() == self.generation:
                    self.reloads += 1
                    break
            else:
                self.problem("reload", f"routes.yaml {self.generation} not live after 10 seconds")

    async def live(self):
        """The generation of the routes that answer; None, and a problem, without an answer."""
        try:
            return int(await self.get(self.port, "/generation"))
        except (OSError, Failed, ValueError, asyncio.IncompleteReadError) as e:
            self.problem("reload", f"/generation: {type(e).__name__} {e}")

    # Measurements

    async def get(self, port, path):
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        try:
            writer.write(f"GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode())
            _, headers = await asyncio.wait_for(head(reader), 10)
            return (await asyncio.wait_for(body(reader, headers), 10)).decode()
        finally:
            writer.close()

    async def metrics(self):
        """Metric to value, labels summed over."""
        found = collections.Counter()
        for line in (await self.get(self.management, "/metrics")).splitlines():
            if line and line[0] != "#":
                name, value = line.rsplit(" ", 1)
                found[name.split("{")[0]] += float(value)
        return found

    def process(self, pid):
        """Kilobytes held (what the kernel cannot take back), threads, sockets and other files."""
        with open(f"/proc/{pid}/status") as f:
            status = dict(line.split(":", 1) for line in f)
        links = []
        for fd in os.listdir(f"/proc/{pid}/fd"):
            try:
                links.append(os.readlink(f"/proc/{pid}/fd/{fd}"))
            except FileNotFoundError:
                pass
        sockets = sum(link.startswith("socket:") for link in links)
        held = sum(int(status[f].split()[0]) for f in ("RssAnon", "RssShmem"))
        return held, int(status["Threads"]), sockets, len(links) - sockets

    async def sample(self):
        with open(self.dir / "samples.csv", "w", newline="") as f:
            rows = csv.writer(f)
            rows.writerow("time loading exchanges delivered waiting connections requests journal_files".split() +
                          [f"{p}_{v}" for p in ("gateway", "tailer") for v in ("held_kb", "threads", "sockets", "files")])
            while True:
                try:
                    m = await self.metrics()
                    if m["r7_gateway_health"] == 2:
                        self.problem("health", "the gateway reports ERROR")
                    now = [self.process(pid) for pid in self.pids]
                    self.floors = [min(held, p[0]) for held, p in zip(self.floors, now)]
                    rows.writerow([int(time.time()), int(self.clients.loading), self.book.next - 1, self.book.delivered,
                                   len(self.book.must), int(m["r7_connections_active"]),
                                   int(m["r7_route_active_requests"]), self.segments(),
                                   *now[0], *now[1]])
                    f.flush()
                except (OSError, TimeoutError, Failed, asyncio.IncompleteReadError) as e:
                    if not all(os.path.exists(f"/proc/{pid}") for pid in self.pids):
                        self.problem("process", "the gateway or the tailer is gone")
                        self.stopping.set()
                        return
                    self.problem("management", f"{type(e).__name__} {e}")
                for old in (self.dir / "warc").glob("*.warc.zst"):
                    old.unlink()
                # The gateway keeps what the tailer has not read: a stuck one must not fill the host's disk
                if shutil.disk_usage(self.dir).free < MIN_FREE:
                    self.problem("disk", f"less than {MIN_FREE >> 30} GB free: stopped")
                    self.stopping.set()
                await asyncio.sleep(10)

    def segments(self):
        return sum(1 for f in os.listdir(self.dir / "journals") if f.endswith((".r7f", ".flux")))

    async def quiet(self):
        """Waits until nothing is going on any more, and measures what is left."""
        begun = time.monotonic()
        while time.monotonic() - begun < DRAIN:
            await asyncio.sleep(1)
            m = await self.metrics()
            if not (m["r7_connections_active"] or m["r7_route_active_requests"] or
                    m["r7_route_active_websockets"] or self.book.must):
                break
        else:
            self.problem("quiet", f"after {DRAIN}s: {m['r7_connections_active']:.0f} connections, "
                         f"{m['r7_route_active_requests']:.0f} requests, "
                         f"{m['r7_route_active_websockets']:.0f} tunnels, {len(self.book.must)} exchanges undelivered")
        await asyncio.sleep(SETTLE)
        sent = self.book.next - self.book.first
        self.book.close()
        gateway, tailer = self.process(self.pids[0]), self.process(self.pids[1])
        floors = [min(held, now[0]) for held, now in zip(self.floors, (gateway, tailer))]
        self.floors = [float("inf")] * 2
        if self.cycles and gateway[2] > self.cycles[0]["gateway"][2]:
            self.problem("quiet", f"{gateway[2]} sockets open, {self.cycles[0]['gateway'][2]} at the start")
        times = sorted(self.clients.latencies) or [0]
        self.cycles.append({
            "at": time.monotonic() - self.begun, "exchanges": sent, "gateway": gateway, "tailer": tailer, "floors": floors,
            "segments": self.segments(), "p50": times[len(times) // 2] * 1000, "p99": times[len(times) * 99 // 100] * 1000})
        self.report()
        print(f"{datetime.now():%F %T} cycle {len(self.cycles) - 1}: {sent} exchanges, gateway {floors[0]} KB, "
              f"tailer {floors[1]} KB, {sum(self.problems.values())} problems", flush=True)

    async def run(self):
        self.start()
        loop = asyncio.get_running_loop()
        for number in (signal.SIGINT, signal.SIGTERM):
            loop.add_signal_handler(number, self.stopping.set)
        server = await asyncio.start_server(Upstream(self.book).serve, "127.0.0.1", self.upstream_port, backlog=1000)
        await self.started()
        self.begun = time.monotonic()
        print(f"{self.args.image} on 127.0.0.1:{self.port}, dashboard on http://127.0.0.1:{self.management}, "
              f"results in {self.dir}", flush=True)
        background = [asyncio.create_task(self.guarded(t)) for t in (self.read_lines(), self.sample())]
        await self.quiet()      # what it has before the first request
        self.begun = time.monotonic()
        while not self.stopping.is_set() and (left := self.begun + self.args.duration - time.monotonic()) > 0:
            reloads = asyncio.create_task(self.guarded(self.reload()))
            await self.clients.load(self.wait(min(self.args.cycle, left)))
            reloads.cancel()
            await asyncio.gather(reloads, return_exceptions=True)
            # sample() looks every 10 seconds, which the end of the run may not leave it
            if not all(os.path.exists(f"/proc/{pid}") for pid in self.pids):
                self.problem("process", "the gateway or the tailer is gone")
                break
            await self.quiet()
        self.stopping.set()
        for task in background:
            task.cancel()
        server.close()

    async def wait(self, limit):
        try:
            await asyncio.wait_for(self.stopping.wait(), limit)
        except TimeoutError:
            pass

    def finish(self):
        for name in self.names:
            if name == self.names[0]:
                with open(self.dir / "gateway.log", "wb") as f:
                    subprocess.run(["docker", "logs", name], stdout=f, stderr=subprocess.STDOUT)
            subprocess.run(["docker", "stop", "-t", "20", name], capture_output=True)
            subprocess.run(["docker", "rm", "-f", name], capture_output=True)
        for log in ("gateway.log", "tailer.log"):
            text = (self.dir / log).read_text(errors="replace") if (self.dir / log).exists() else ""
            for line in text.splitlines():
                # The broken routes.yaml that reload() writes is refused with an ERROR, as it must be
                if "panicked" in line or " ERROR " in line and "routes.broken" not in line:
                    self.problem("log", f"{log}: {line[:300]}")
        verdict = self.report()
        if not verdict.startswith("FAILED"):    # evidence otherwise
            for name in ("journals", "warc", "checkpoints"):
                shutil.rmtree(self.dir / name, ignore_errors=True)
        return verdict

    # The verdict

    def growth(self, values):
        """Growth over the second half of the run, and how much of it would be noise. In the first
        half memory still fills up: caches, pools, the allocator's own. The slope is the median of
        those between all pairs of measurements, which one odd measurement does not move."""
        points = list(enumerate(values))[len(values) // 2:]
        slope = statistics.median((b - a) / (j - i) for i, a in points for j, b in points if j > i)
        level = statistics.median(v - slope * i for i, v in points)
        noise = statistics.median(abs(v - slope * i - level) for i, v in points)
        return slope * (len(points) - 1), 3 * noise

    def report(self):
        failed = [f"{count} × {kind}" for kind, count in self.problems.items()]
        loaded, memory = self.cycles[1:], []
        for i, who in enumerate(("gateway", "tailer")):
            held = [c["floors"][i] for c in loaded]
            if len(held) < MIN_CYCLES:
                memory.append(f"- {who}: {len(held)} cycles, {MIN_CYCLES} are needed to judge")
                continue
            grown, noise = self.growth(held)
            limit = max(GROWTH_KB, GROWTH_SHARE * statistics.median(held), noise)
            memory.append(f"- {who}: {held[0] / 1024:.1f} MB after the first cycle, {held[-1] / 1024:.1f} MB after "
                          f"the last, {grown / 1024:+.1f} MB over the second half (limit {limit / 1024:.1f} MB)")
            if grown > limit:
                failed.append(f"{who} memory grows")
        if len(loaded) < MIN_CYCLES and not failed:
            verdict = "INCOMPLETE: nothing failed, but too few cycles to judge memory"
        else:
            verdict = "FAILED: " + ", ".join(failed) if failed else "PASSED"
        lines = [f"# Soak test: {verdict}", "",
                 f"- Image: `{self.args.image}` {self.image}",
                 f"- Ran {self.cycles[-1]['at'] / 3600 if self.cycles else 0:.2f} hours, {len(loaded)} cycles, "
                 f"{sum(c['exchanges'] for c in loaded):,} exchanges, {self.reloads} reloads",
                 f"- Delivered by the tailer: {self.book.delivered:,}; incomplete: {dict(self.book.incomplete) or 'none'}",
                 f"- Clients: {dict(self.clients.done)}", "", "The least memory held in each cycle:", "", *memory, ""]
        for kind, examples in self.examples.items():
            lines += [f"## {kind}: {self.problems[kind]}", "", *(f"- {e}" for e in examples), ""]
        lines += ["## Cycles, measured when quiet", "",
                  "| Hours | Exchanges | p50 ms | p99 ms | Gateway MB | threads | sockets | files | Tailer MB | "
                  "threads | files | Segments |", "|" + "---:|" * 12]
        for c in self.cycles:
            g, t, floors = c["gateway"], c["tailer"], c["floors"]
            lines.append(f"| {c['at'] / 3600:.2f} | {c['exchanges']:,} | {c['p50']:.1f} | {c['p99']:.1f} | "
                         f"{floors[0] / 1024:.1f} | {g[1]} | {g[2]} | {g[3]} | {floors[1] / 1024:.1f} | {t[1]} | {t[3]} | {c['segments']} |")
        (self.dir / "report.md").write_text("\n".join(lines) + "\n")
        return verdict


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--image", default="ghcr.io/ethlo/r7:main")
    parser.add_argument("--duration", type=seconds, default="24h")
    parser.add_argument("--cycle", type=seconds, default="30m", help="how long each cycle's load lasts (30m)")
    parser.add_argument("--rate", type=float, default=300, help="well-behaved requests a second (300)")
    parser.add_argument("--reload", type=seconds, default="1m", help="time between edits of routes.yaml (1m)")
    parser.add_argument("--cpus", type=float, default=2, help="CPUs each container may use (2)")
    parser.add_argument("--results", help="directory to create (soak/results/<time>)")
    soak = Soak(parser.parse_args())
    # Always the newest `main`, unless it was built here
    if subprocess.run(["docker", "pull", soak.args.image], capture_output=True).returncode:
        print(f"{soak.args.image} not pulled: running the local one", flush=True)
    soak.docker("image", "inspect", soak.args.image)
    soak.dir.mkdir(parents=True)        # never one that exists: what is in it is another run's
    try:
        asyncio.run(soak.run())
    except (Exception, SystemExit) as e:    # the latter from a container that did not start
        traceback.print_exc()
        soak.problem("script", f"{type(e).__name__} {e}")
    finally:
        verdict = soak.finish()
    print(f"{verdict}\n{soak.dir}/report.md")
    return 0 if verdict == "PASSED" else 1


if __name__ == "__main__":
    sys.exit(main())
