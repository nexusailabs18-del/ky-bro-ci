#!/usr/bin/env python3
"""Pool supervisor: keeps all 4 lanes assigned, never creates a new sandbox.

Reuse model -- a lane conversation is created once and then fed new tasks with
POST /events {run:true}. This loop only *dispatches queued work*; it never
top-ups the pool silently. If a lane's task ends without a queued successor the
lane is parked as `idle` and logged, because picking the next task is the
orchestrator's judgement call, not a heuristic's.

Queue layout:  queue/<LANE>/<NN>-<slug>.md   (dispatched in name order)
Standing:      standing/<LANE>/*.md, rotated when the queue runs dry so a lane
               is never idle waiting for a human to think of something.
State:         lane_ids.json (shared with coord.py), rotation.json, pool.log
"""
import json
import os
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone

import blockers

ROOT = os.path.dirname(os.path.abspath(__file__))
QUEUE = os.path.join(ROOT, "queue")
LOG = os.path.join(ROOT, "pool.log")
STANDING = os.path.join(ROOT, "standing")
ROTATION = os.path.join(ROOT, "rotation.json")
LANES = ["L1", "L2", "L3", "L4"]
STANDING_COOLDOWN = 15  # seconds between auto-issued standing tasks per lane
STANDING_MIN_GAP = 600  # hard floor between audits per lane, even when forced


def log(msg: str) -> None:
    line = f"{datetime.now(timezone.utc).isoformat(timespec='seconds')} {msg}"
    with open(LOG, "a") as f:
        f.write(line + "\n")
    print(line, flush=True)


def coord(*args: str) -> str:
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "coord.py"), *args],
        capture_output=True,
        text=True,
    )
    return (r.stdout + r.stderr).strip()


def state_of(lane: str) -> str:
    reg = json.load(open(os.path.join(ROOT, "lane_ids.json")))
    l = reg["lanes"].get(lane)
    if not l:
        return "missing"
    out = coord("status")
    for row in out.splitlines():
        if row.startswith(lane + " "):
            return row.split()[1]
    return "unknown"


def pull_standing(lane: str, force: bool = False):
    """Copy the next standing task into the queue. Returns the path or None.

    Standing tasks are repeatable audits (drift checks), so they can be issued
    forever. The cooldown stops a fast-finishing audit from spinning the lane in
    a tight loop and burning tokens overnight.
    """
    d = os.path.join(STANDING, lane)
    if not os.path.isdir(d):
        return None
    files = sorted(f for f in os.listdir(d) if f.endswith(".md"))
    if not files:
        return None
    try:
        rot = json.load(open(ROTATION))
    except Exception:
        rot = {}
    st = rot.get(lane, {"next": 0, "issued": 0, "last": 0})
    # A floor that `force` cannot bypass. With no cooldown here, an exhausted
    # board turns every lane into a hot loop: 5,164 audits were issued this way,
    # each a full agent turn spent re-confirming that nothing had drifted.
    gap = STANDING_MIN_GAP if force else STANDING_COOLDOWN
    if time.time() - st.get("last", 0) < gap:
        return None
    src = files[st["next"] % len(files)]
    st["next"] += 1
    st["issued"] = st.get("issued", 0) + 1
    st["last"] = time.time()
    rot[lane] = st
    os.makedirs(os.path.join(QUEUE, lane), exist_ok=True)
    dst = os.path.join(QUEUE, lane, f"s{st['issued']:03d}-{src}")
    with open(os.path.join(d, src)) as f:
        body = f.read()
    with open(dst, "w") as f:
        f.write(body)
    json.dump(rot, open(ROTATION, "w"), indent=1)
    return dst


def next_task(lane: str):
    d = os.path.join(QUEUE, lane)
    if not os.path.isdir(d):
        return None
    for name in sorted(os.listdir(d)):
        if name.endswith(".md"):
            return os.path.join(d, name)
    return None


BACKLOG_STAMP = os.path.join(ROOT, "backlog_writer.stamp")
BACKLOG_MIN_OPEN = 6
BACKLOG_EVERY_S = 1800
_backlog_lock = threading.Lock()


def refill_backlog():
    """Keep the board from draining into audits: ask qwen for new items when low.

    Without this the supervisor recycles the same items as audits forever, which
    is churn rather than progress.
    """
    if not _backlog_lock.acquire(blocking=False):
        return
    try:
        bl, st = blockers.load_blockers(), blockers.load_state()
        open_n = sum(1 for b in bl if not st.get(b, {}).get("done"))
        if open_n >= BACKLOG_MIN_OPEN:
            return
        last = os.path.getmtime(BACKLOG_STAMP) if os.path.exists(BACKLOG_STAMP) else 0
        if time.time() - last < BACKLOG_EVERY_S:
            return
        log(f"backlog: {open_n} open (<{BACKLOG_MIN_OPEN}), asking qwen for more")
        r = subprocess.run([sys.executable, os.path.join(ROOT, "backlog_writer.py")],
                           capture_output=True, text=True, timeout=900)
        for line in (r.stdout or "").strip().split("\n")[-6:]:
            log("backlog: " + line)
        if r.returncode != 0:
            log("backlog: writer failed rc=%d %s" % (r.returncode, (r.stderr or "")[:200]))
        open(BACKLOG_STAMP, "w").write(str(int(time.time())))
    except Exception as e:
        log(f"backlog: refill error {e!r}")
    finally:
        _backlog_lock.release()


def main() -> None:
    log("supervisor start")
    while True:
        try:
            for bid, lane in blockers.expire_leases():
                log(f"{lane}: LEASE EXPIRED {bid} -> back on the board")
            reopened = blockers.reopen_for_head()
            if reopened:
                log(f"reopened {len(reopened)} head-validated item(s): {', '.join(reopened)}")
            elif blockers.board_drained():
                # A drained board means the work is done, not that it should be
                # repeated. Only repeat:always cards re-arm; otherwise wait for
                # generated work instead of re-running the same board.
                n = blockers.recycle()
                if n:
                    log(f"RECYCLE wave {n} (repeat:always cards re-armed)")
                elif time.time() - STATE.get("_last_dry_log", 0) > 1800:
                    log("board complete -- nothing to re-arm; waiting for new work")
                    STATE["_last_dry_log"] = time.time()

            for lane in LANES:
                st = state_of(lane)
                reg = json.load(open(os.path.join(ROOT, "lane_ids.json")))
                prev = reg["lanes"].get(lane, {}).get("task") or ""

                # A busy lane gets its successor queued now, so finishing does not
                # leave a gap while the cooldown runs. This is what stopped lanes
                # from parking in `finished` for minutes at a time.
                if st in ("running", "pending", "starting"):
                    # A lane busy on a backstop audit is handed the next real
                    # blocker the moment one frees up, even when a standing
                    # successor is already queued: otherwise the queued audit
                    # wins the race and the lane never returns to the board.
                    got = blockers.claim(lane) if prev.startswith("s") else None
                    if got:
                        log(f"{lane}: queued real successor {os.path.basename(got[0])}")
                    elif not next_task(lane):
                        task = pull_standing(lane, force=True)
                        if task:
                            log(f"{lane}: prefetched successor {os.path.basename(task)}")
                    continue

                rel = blockers.release(lane, prev)
                if rel:
                    log(f"{lane}: blocker {rel}")

                task = next_task(lane)
                # A queued standing audit must never outrank real board work:
                # the lane would otherwise finish a blocker and immediately
                # drift back into an audit while the board still has items.
                if task and os.path.basename(task).startswith("s"):
                    got = blockers.claim(lane)
                    if got:
                        task, bid = got
                        log(f"{lane}: real work beats queued audit -> {bid}")
                if not task:
                    got = blockers.claim(lane)
                    if got:
                        task, bid = got
                        log(f"{lane}: claimed blocker {bid} (area-disjoint)")
                if not task:
                    task = pull_standing(lane, force=True)
                    if task:
                        log(f"{lane}: queue dry, issued standing {os.path.basename(task)}")
                if task:
                    out = coord("assign", lane, task)
                    log(f"{lane} {st} -> dispatch {os.path.basename(task)}: {out}")
                    os.rename(task, task + ".dispatched")
                else:
                    msg = f"{lane} {st}: NO WORK -- board empty, standing on cooldown"
                    log(msg)
                    blockers.inbox("ALERT " + msg)
        except Exception as e:  # the supervisor must never die
            log(f"supervisor error: {e!r}")
        threading.Thread(target=refill_backlog, daemon=True).start()
        time.sleep(20)


if __name__ == "__main__":
    main()
