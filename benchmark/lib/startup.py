#!/usr/bin/env python3
"""Time from a gateway's start to its first answer.

    startup.py measure <port> <path> <comm> <timeout-s> <armed-file>   # prints milliseconds

Started before the gateway, which is launched once <armed-file> exists. It watches /proc for a new process whose name (comm) becomes
<comm> ("java", "r7"), which happens at its exec, then asks GET <path> on 127.0.0.1:<port>
every millisecond, a new connection each time, until one answers 2xx; it prints the
milliseconds between the two. Through a route, so the first answer includes the gateway's
first upstream connection: what a client waiting on a cold start sees.

Neither Docker's State.StartedAt nor a process's start time in /proc/<pid>/stat will do:
StartedAt came ~90 ms before the Rust gateway ran (it starts in ~12 ms), and the stat start
time is the fork of runc's init, long before the exec, in 10 ms ticks. curl in a shell loop
would cost more per try than the Rust gateway takes to start.
"""

import os
import re
import socket
import sys
import time


def wait(port, path, timeout):
    request = ("GET %s HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n" % path).encode()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1) as s:
                s.sendall(request)
                head = s.recv(64)
            now = time.time_ns()
            if re.match(rb"HTTP/1\.[01] 2\d\d ", head):
                return now
        except OSError:
            pass
        time.sleep(0.001)
    return None


def pids():
    return {int(p) for p in os.listdir("/proc") if p.isdigit()}


def comm(pid):
    try:
        with open(f"/proc/{pid}/comm") as f:
            return f.read().strip()
    except OSError:
        return None


def exec_seen(name, timeout, armed):
    """The wall clock (ns) at which a process that was not <name> when this was called first
    shows <name> as its comm, or None. A process keeps its comm until it execs, so a pid that
    was not <name> yet is looked at again on every pass. <armed> is created once the processes
    that already were <name> are known: the gateway must not exec before that."""
    old = {p for p in pids() if comm(p) == name}
    open(armed, "w").close()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for p in pids() - old:
            if comm(p) == name:
                return time.time_ns()
        time.sleep(0.0002)
    return None


if __name__ == "__main__":
    if len(sys.argv) != 7 or sys.argv[1] != "measure":
        sys.exit(__doc__)
    port, path, name, timeout = int(sys.argv[2]), sys.argv[3], sys.argv[4], float(sys.argv[5])
    started = exec_seen(name, timeout, sys.argv[6])
    if started is None:
        sys.exit("no new %s process within %s s" % (name, timeout))
    ready = wait(port, path, timeout)
    if ready is None:
        sys.exit("no 2xx on :%d%s within %s s" % (port, path, timeout))
    print("%.1f" % ((ready - started) / 1e6))
