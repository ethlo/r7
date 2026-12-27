#!/usr/bin/env python3
"""CPU seconds (user + system) a process tree has used so far, read from /proc.

    cpu.py <pid>

The tree is <pid> and its descendants, so nginx's workers, a container's init and a launcher's
child JVM all count. These are the counters cgroup cpuacct sums, and they read the same for a
host JVM and a container's processes (as root). Prints nothing when <pid> is gone.
"""

import os
import sys

TICK = os.sysconf("SC_CLK_TCK")


def tree(root):
    pids, i = [root], 0
    while i < len(pids):
        p = pids[i]
        i += 1
        try:
            for t in os.listdir(f"/proc/{p}/task"):
                with open(f"/proc/{p}/task/{t}/children") as f:
                    pids += [int(c) for c in f.read().split()]
        except OSError:
            pass
    return pids


def ticks(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])   # utime, stime
    except (OSError, IndexError, ValueError):
        return 0


if __name__ == "__main__":
    root = int(sys.argv[1])
    if os.path.isdir(f"/proc/{root}"):
        print("%.3f" % (sum(ticks(p) for p in tree(root)) / TICK))
