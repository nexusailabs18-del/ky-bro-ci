#!/usr/bin/env python3
"""Blocker board with file-disjoint claiming.

Four lanes run on one sandbox. If they all audit the same thing they duplicate
work and collide on files, so each blocker declares an *area* and a lane may
only hold one blocker whose area no other lane currently holds. Claims are
released when the lane's report file appears; a blocker whose report is missing
goes back to the pool so another lane can retry it.
"""
import io
import json
import os
import shutil
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
BLOCKERS = os.path.join(ROOT, "blockers")
STATE = os.path.join(ROOT, "blockers", "state.json")
QUEUE = os.path.join(ROOT, "queue")
MAX_ATTEMPTS = 3
LEASE_SECONDS = 45 * 60
INBOX = os.path.join(ROOT, "INBOX.md")


def load_blockers():
    out = {}
    if not os.path.isdir(BLOCKERS):
        return out
    for name in sorted(os.listdir(BLOCKERS)):
        if not name.endswith(".md"):
            continue
        bid = name[:-3]
        meta = {}
        with io.open(os.path.join(BLOCKERS, name), encoding="utf-8") as f:
            for line in f:
                if line.strip() == "":
                    break
                if ":" in line:
                    k, v = line.split(":", 1)
                    meta[k.strip()] = v.strip()
        out[bid] = {
            "area": meta.get("area", "?"),
            "priority": int(meta.get("priority", 9)),
            "report": meta.get("report", ""),
            "repeat": meta.get("repeat", "never"),
            "mode": (meta.get("mode", "write") or "write").strip().lower(),
            "path": os.path.join(BLOCKERS, name),
        }
    return out


def head():
    """Current repo HEAD, used to decide whether a finished audit is still valid."""
    try:
        import subprocess
        r = subprocess.run(
            ["git", "-C", "/workspace/project/ky-bro-ci", "rev-parse", "HEAD"],
            capture_output=True, text=True, timeout=10)
        return r.stdout.strip() or None
    except Exception:
        return None


def inbox(msg):
    import datetime
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    line = f"- {stamp} {msg}\n"
    with io.open(INBOX, "a", encoding="utf-8") as f:
        f.write(line)
    return line.strip()


def reopen_for_head():
    """Anti-deadlock: a drift audit is only 'done' for the tree it audited.

    When HEAD moves, every repeat=head item that was completed against an older
    commit becomes ready again, so the board refills itself instead of emptying
    permanently.
    """
    h = head()
    if not h:
        return []
    bl = load_blockers()
    st = load_state()
    reopened = []
    for bid, b in bl.items():
        s = st.get(bid, {})
        if not s.get("done"):
            continue
        if b.get("repeat") != "head":
            continue
        if s.get("valid_for_head") == h:
            continue
        s.pop("done", None)
        s.pop("owner", None)
        s.pop("valid_for_head", None)
        s["attempts"] = 0
        st[bid] = s
        reopened.append(bid)
    if reopened:
        save_state(st)
        inbox(f"reopened {len(reopened)} head-validated item(s) at HEAD {h[:7]}: {', '.join(reopened)}")
    return reopened


def expire_leases():
    """A claim older than the lease goes back to the pool (stuck-lane deadlock)."""
    bl = load_blockers()
    st = load_state()
    now = time.time()
    expired = []
    for bid, s in st.items():
        if s.get("done") or not s.get("owner"):
            continue
        if s.get("lease_until", 0) and s["lease_until"] < now:
            expired.append((bid, s["owner"]))
            s.pop("owner", None)
            s.pop("lease_until", None)
            s["attempts"] = s.get("attempts", 0) + 1
    if expired:
        save_state(st)
        for bid, lane in expired:
            inbox(f"LEASE EXPIRED {bid} held by {lane} -- returned to the board")
    return expired


def load_state():
    try:
        return json.load(open(STATE))
    except Exception:
        return {}


def save_state(st):
    # Write-then-rename: a crash mid-write would otherwise leave a truncated
    # state.json and silently reopen every blocker on the board.
    tmp = STATE + ".tmp"
    with open(tmp, "w") as fh:
        json.dump(st, fh, indent=1)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, STATE)


def held_areas(st, exclude_lane=None, bl=None):
    """Areas locked by another lane.

    Only `mode: write` items edit the shared checkout, so only they need the
    area to themselves. Read-only investigations each write their own report and
    could otherwise starve three lanes whenever the board is single-area.
    """
    bl = bl if bl is not None else load_blockers()
    areas = set()
    for bid, s in st.items():
        if bid.startswith("_") or s.get("done"):
            continue
        if s.get("owner") and s["owner"] != exclude_lane:
            if (bl.get(bid) or {}).get("mode", "write") == "write":
                areas.add(s.get("area", "?"))
    return areas


def claimable(bl, st, lane=None):
    """Card ids `claim()` would accept right now, in claim()'s preference order.

    The single definition behind `claim()`, the `coord.py status` counter and the
    `checker.py` `board-claimable` check: an area held by another lane blocks only
    `mode: write` cards, so a read-only card in a held area stays claimable.
    `lane` only sets the rotation penalty (the area that lane just left sorts last).
    """
    writes_in_flight = {
        (bl.get(bid) or {}).get("area")
        for bid, s in st.items()
        if not bid.startswith("_") and s.get("owner") and s["owner"] != lane
        and (bl.get(bid) or {}).get("mode", "write") == "write"
    }
    last = ((st.get("_meta") or {}).get("last_area") or {}).get(lane)
    cands = []
    for bid, b in bl.items():
        s = st.get(bid, {})
        if s.get("done") or s.get("owner"):
            continue
        if s.get("attempts", 0) >= MAX_ATTEMPTS:
            continue
        if b["mode"] == "write" and b["area"] in writes_in_flight:
            continue
        cands.append((0 if b["area"] != last else 1, b["priority"], bid))
    cands.sort()
    return [bid for _, _, bid in cands]


def stalled(bl, st):
    """Cards that are open but can no longer be claimed: attempts are exhausted.

    Without this they are indistinguishable from a finished board. That is how a
    board can read "77/79 done, 0 claimable" while two real cards sit abandoned --
    and how an empty claimable set silently turns the pool into an audit loop.
    """
    return [
        bid for bid, b in bl.items()
        if not st.get(bid, {}).get("done")
        and st.get(bid, {}).get("attempts", 0) >= MAX_ATTEMPTS
    ]


def claim(lane):
    """Claim the highest-priority blocker in an area no other lane holds."""
    bl = load_blockers()
    st = load_state()
    ids = claimable(bl, st, lane)
    if not ids:
        return None
    bid = ids[0]
    st[bid] = {
        "owner": lane,
        "area": bl[bid]["area"],
        "at": time.time(),
        "lease_until": time.time() + LEASE_SECONDS,
        "attempts": st.get(bid, {}).get("attempts", 0),
    }
    meta = st.setdefault("_meta", {})
    meta.setdefault("last_area", {})[lane] = bl[bid]["area"]
    save_state(st)
    inbox(f"{lane} claimed {bid} (area {bl[bid]['area']})")
    os.makedirs(os.path.join(QUEUE, lane), exist_ok=True)
    dst = os.path.join(QUEUE, lane, f"b-{bid}.md")
    shutil.copyfile(bl[bid]["path"], dst)
    return dst, bid


def release(lane, task_name):
    """Called when a lane is idle. Marks its blocker done if the report exists."""
    if not task_name or not task_name.startswith("b-"):
        return None
    bid = task_name[2:].replace(".md", "").replace(".dispatched", "")
    bl = load_blockers()
    st = load_state()
    s = st.get(bid)
    if not s or s.get("owner") != lane:
        return None
    report = bl.get(bid, {}).get("report", "")
    have_report = bool(report) and os.path.exists(os.path.join(ROOT, report))
    if have_report:
        s["done"] = True
        s["valid_for_head"] = head()
        s.pop("owner", None)
        s.pop("lease_until", None)
        save_state(st)
        inbox(f"{lane} FINISHED {bid} -- {report} exists")
        return f"{bid} done"
    s.pop("owner", None)
    s["attempts"] = s.get("attempts", 0) + 1
    save_state(st)
    return f"{bid} released (no report, attempt {s['attempts']})"

def wave():
    """Current wave number. A wave is one full pass over the board."""
    st = load_state()
    return st.get("_meta", {}).get("wave", 1)


def board_drained():
    """True when every blocker has a report on disk. A drained board is not an
    error: it means this wave is finished and the next one can start."""
    bl = load_blockers()
    st = load_state()
    if not bl:
        return False
    return all(st.get(b, {}).get("done") for b in bl)


def recycle():
    """Re-arm only what is *meant* to repeat.

    This used to wipe the done flag on every card and archive their reports, so
    the same 79 items ran wave after wave: thirteen waves of re-verifying
    finished work, and never a new question asked. A verified card is evidence,
    and evidence is not discarded to make a counter look busy.

    `repeat: head` cards are reopened by reopen_for_head() when HEAD moves --
    that is the real "verify it again" trigger. Only `repeat: always` re-arms
    here. Returns the new wave number, or None when there was nothing to re-arm:
    the board is genuinely complete and the next work has to be generated.
    """
    bl, st = load_blockers(), load_state()
    rearm = [
        bid for bid, b in bl.items()
        if st.get(bid, {}).get("done") and b.get("repeat") == "always"
    ]
    if not rearm:
        return None
    n = st.get("_meta", {}).get("wave", 1) + 1
    arch = os.path.join(ROOT, "reports", "wave%d" % (n - 1))
    moved = 0
    for bid in rearm:
        rep = bl[bid].get("report")
        if rep:
            src = os.path.join(ROOT, rep)
            if os.path.exists(src):
                dst = os.path.join(arch, os.path.basename(rep))
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                if not os.path.exists(dst):
                    shutil.move(src, dst)
                    moved += 1
        st[bid] = {}
    st.setdefault("_meta", {})["wave"] = n
    save_state(st)
    inbox("RECYCLE wave %d -- %d item(s) re-armed, %d report(s) archived to reports/wave%d/"
          % (n, len(rearm), moved, n - 1))
    return n
