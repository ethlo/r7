#!/usr/bin/env python3
"""Time from a gateway's start to its first answer.

    startup.py measure <port> <path> <comm> <timeout-s> <armed-file> > <file>
    startup.py pick <file> <pid>                # prints the milliseconds for <pid>'s tree

measure is started before the gateway, which is launched once <armed-file> exists. It watches
/proc for processes whose name (comm) becomes <comm> ("java", "r7"), which happens at their
exec, and once one has, asks GET <path> on 127.0.0.1:<port> every millisecond, a new
connection each time, until one answers 2xx. It writes "exec <pid> <ns>" for every such
process and "ready <ns>" for the answer. pick then takes the exec in the gateway's own process
tree (run.sh passes its pid once the gateway is up; a launcher may run the JVM as a child), so an unrelated process of the same name that
started meanwhile is never paired with the gateway's answer. Through a route, so the first
answer includes the gateway's first upstream connection: what a client waiting on a cold start
sees.

Neither Docker's State.StartedAt nor a process's start time in /proc/<pid>/stat will do:
StartedAt came ~90 ms before the Rust gateway ran (it starts in ~10 ms), and the stat start
time is the fork of runc's init, long before the exec, in 10 ms ticks. curl in a shell loop
would cost more per try than the Rust gateway takes to start.
"""

import os
import re
import socket
import sys
import time

from cpu import tree


def answered(port, request):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1) as s:
            s.sendall(request)
            head = s.recv(64)
        return re.match(rb"HTTP/1\.[01] 2\d\d ", head) is not None
    except OSError:
        return False


def pids():
    return {int(p) for p in os.listdir("/proc") if p.isdigit()}


def comm(pid):
    try:
        with open(f"/proc/{pid}/comm") as f:
            return f.read().strip()
    except OSError:
        return None


def measure(port, path, name, timeout, armed, out):
    """A process keeps its comm until it execs, so a pid that was not <name> yet is looked at
    again on every pass. <armed> is created once the processes that already were <name> are
    known: the gateway must not exec before that."""
    request = ("GET %s HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n" % path).encode()
    seen = {p for p in pids() if comm(p) == name}
    open(armed, "w").close()
    execs = 0
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for p in pids() - seen:
            if comm(p) == name:
                seen.add(p)
                execs += 1
                out.write("exec %d %d\n" % (p, time.time_ns()))
        if execs and answered(port, request):
            out.write("ready %d\n" % time.time_ns())
            return True
        time.sleep(0.0002 if not execs else 0.001)
    return False


def pick(path, pid):
    execs, ready = {}, None
    with open(path) as f:
        for line in f:
            parts = line.split()
            if parts[0] == "exec":
                execs[int(parts[1])] = int(parts[2])
            elif parts[0] == "ready":
                ready = int(parts[1])
    mine = [execs[p] for p in tree(pid) if p in execs]
    if ready is None or not mine:
        return None
    return (ready - min(mine)) / 1e6


if __name__ == "__main__":
    if len(sys.argv) == 7 and sys.argv[1] == "measure":
        ok = measure(int(sys.argv[2]), sys.argv[3], sys.argv[4], float(sys.argv[5]), sys.argv[6], sys.stdout)
        sys.exit(0 if ok else "no new %s process answered on :%s%s within %s s" % (
            sys.argv[4], sys.argv[2], sys.argv[3], sys.argv[5]))
    elif len(sys.argv) == 4 and sys.argv[1] == "pick":
        ms = pick(sys.argv[2], int(sys.argv[3]))
        if ms is None:
            sys.exit("the gateway's process (pid %s) was not among the processes seen to start" % sys.argv[3])
        print("%.1f" % ms)
    else:
        sys.exit(__doc__)
