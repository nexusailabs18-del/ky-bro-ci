#!/usr/bin/env python3
"""Engine CPU time for one page, measured from wait4(2) rusage (microseconds).

    python3 tools/measure/vis-geom-cpu.py --url URL [--reps N] [--env K=V ...]

Prints one row per rep: utime_ms, stime_ms, cpu_ms, wall_ms. The engine is
killed after the CDP driver returns; its own rusage is read from wait4, so the
number excludes node/driver cost.
"""
import argparse, json, os, socket, subprocess, sys, time

def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--engine", default="/workspace/subagents/artifact-pin5/kyvelix")
    ap.add_argument("--driver", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "cdp_scrape.mjs"))
    ap.add_argument("--reps", type=int, default=5)
    ap.add_argument("--env", action="append", default=[])
    a = ap.parse_args()
    print("utime_ms\tstime_ms\tcpu_ms\twall_ms")
    for _ in range(a.reps):
        port = free_port()
        env = dict(os.environ)
        for kv in a.env:
            k, _, v = kv.partition("=")
            env[k] = v
        p = subprocess.Popen([a.engine, f"--remote-debugging-port={port}"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
        for _ in range(200):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    break
            except OSError:
                time.sleep(0.05)
        t0 = time.monotonic()
        subprocess.run(["node", a.driver, str(port), a.url, "25000"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        wall = (time.monotonic() - t0) * 1000
        p.terminate()
        _, status, ru = os.wait4(p.pid, 0)
        u, s = ru.ru_utime * 1000, ru.ru_stime * 1000
        print(f"{u:.1f}\t{s:.1f}\t{u+s:.1f}\t{wall:.1f}")
    return 0

if __name__ == "__main__":
    sys.exit(main())
