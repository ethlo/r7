#!/usr/bin/env python3
"""Memory a process tree holds, read from /proc.

    mem.py read <pid>                    # prints "rss_kb anon_kb"
    mem.py watch <pid> <file> [seconds]  # keeps the peaks in <file> until <pid> is gone

The tree is <pid> and its descendants, as in cpu.py. RSS counts every resident page, the
journal's mapped segment pages included, which the kernel can drop; anonymous memory (heap,
stacks, buffers) is what the process cannot give back, so the report leads with it.

watch samples every [seconds] (default 1) and rewrites <file> after each sample with
"peak_rss_kb=N peak_anon_kb=N", so whoever stops it reads the peaks without a handshake.
"""

import os
import sys
import time

from cpu import tree


def status_kb(pid, field):
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith(field + ":"):
                    return int(line.split()[1])
    except (OSError, ValueError, IndexError):
        pass
    return 0


def read(root):
    pids = tree(root)
    return (sum(status_kb(p, "VmRSS") for p in pids),
            sum(status_kb(p, "RssAnon") for p in pids))


if __name__ == "__main__":
    cmd, root = sys.argv[1], int(sys.argv[2])
    if cmd == "read":
        if os.path.isdir(f"/proc/{root}"):
            print("%d %d" % read(root))
    elif cmd == "watch":
        out = sys.argv[3]
        interval = float(sys.argv[4]) if len(sys.argv) > 4 else 1.0
        peak_rss = peak_anon = 0
        while os.path.isdir(f"/proc/{root}"):
            rss, anon = read(root)
            peak_rss, peak_anon = max(peak_rss, rss), max(peak_anon, anon)
            with open(out + ".tmp", "w") as f:
                f.write("peak_rss_kb=%d peak_anon_kb=%d\n" % (peak_rss, peak_anon))
            os.replace(out + ".tmp", out)
            time.sleep(interval)
    else:
        sys.exit(__doc__)
