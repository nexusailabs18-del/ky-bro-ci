#!/usr/bin/env python3
"""Run a command and report the launched process's own peak RSS, plus the
busiest descendant's peak as context. One JSON line on stdout (or --meta PATH).

Why /proc and not wait4(2): Linux folds a descendant's high-water mark into the
`ru_maxrss` its parent sees, so `getrusage(RUSAGE_CHILDREN)` reports the tallest
process in the whole tree, not the process you launched. Verified on this box:

    peak-rss.py -- sh -c 'python3 -c "a=bytearray(600*1024*1024); a[0]=1"; :'
    -> ru_maxrss 635,916 kB (the grandchild) but sh's own VmHWM is 1,856 kB

`VmHWM` in /proc/<pid>/status is per-process and monotonic, so sampling it for
the launched pid measures that process alone. The parent is re-read every
--interval (default 10 ms) for the whole run; descendants are discovered by a
full /proc sweep every ~250 ms (a sweep costs ~120 ms here, ~2,100 pids), so a
child peak reached between sweeps can be missed — treat child_peak_rss_kb as a
lower bound and parent_peak_rss_kb as the measured figure.

    peak-rss.py [--meta PATH] [--interval S] -- <cmd> [args...]
"""
import json
import os
import subprocess
import sys
import time

SWEEP_INTERVAL = 0.25


def read_status(pid):
    """Return (ppid, name, vmhwm_kb) for pid, or None if it vanished."""
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8", errors="replace") as fh:
            ppid = name = hwm = None
            for line in fh:
                if line.startswith("PPid:"):
                    ppid = int(line.split()[1])
                elif line.startswith("Name:"):
                    name = line.split(None, 1)[1].strip()
                elif line.startswith("VmHWM:"):
                    hwm = int(line.split()[1])
                if ppid is not None and name is not None and hwm is not None:
                    break
            if hwm is None:
                return None
            return ppid, name, hwm
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return None


def sweep():
    table = {}
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            info = read_status(int(entry))
            if info:
                table[int(entry)] = info
    return table


def descendants(table, root):
    kids = {}
    for pid, (ppid, _name, _hwm) in table.items():
        kids.setdefault(ppid, []).append(pid)
    found, stack = set(), [root]
    while stack:
        for child in kids.get(stack.pop(), ()):
            if child not in found:
                found.add(child)
                stack.append(child)
    return found


def main(argv):
    meta_path = None
    interval = 0.01
    while argv:
        if argv[0] == "--meta" and len(argv) >= 2:
            meta_path, argv = argv[1], argv[2:]
        elif argv[0] == "--interval" and len(argv) >= 2:
            interval, argv = float(argv[1]), argv[2:]
        elif argv[0] == "--":
            argv = argv[1:]
            break
        else:
            break
    if not argv:
        sys.stderr.write("usage: peak-rss.py [--meta PATH] [--interval S] -- <cmd> [args...]\n")
        return 2

    started = time.monotonic()
    proc = subprocess.Popen(argv)
    parent_peak = child_peak = 0
    busiest = None
    parent_samples = sweeps = 0
    next_sweep = 0.0
    while True:
        own = read_status(proc.pid)
        if own:
            parent_peak = max(parent_peak, own[2])
            parent_samples += 1
        now = time.monotonic() - started
        if now >= next_sweep:
            table = sweep()
            sweeps += 1
            next_sweep = now + SWEEP_INTERVAL
            for pid in descendants(table, proc.pid):
                info = table.get(pid)
                if info and info[2] > child_peak:
                    child_peak, busiest = info[2], info[1]
        if proc.poll() is not None:
            break
        time.sleep(interval)
    rc = proc.wait()

    meta = {
        "rc": rc,
        "parent_peak_rss_kb": parent_peak,
        "child_peak_rss_kb": child_peak,
        "busiest_child": busiest,
        "parent_samples": parent_samples,
        "sweeps": sweeps,
        "interval_ms": round(interval * 1000, 1),
        "wall_s": round(time.monotonic() - started, 1),
        "cmd": argv,
    }
    line = json.dumps(meta)
    if meta_path:
        with open(meta_path, "w", encoding="utf-8") as fh:
            fh.write(line + "\n")
    else:
        print(line)
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
