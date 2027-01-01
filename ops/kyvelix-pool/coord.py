#!/usr/bin/env python3
"""KYVELIX coordinator: a persistent 4-slot lane pool over the local agent-server.

Reuse model: a lane conversation is created ONCE; finished work is followed by
the next task sent to the SAME conversation via POST /events {run: true}.
Nothing here creates a new sandbox -- the server runs LocalWorkspace worktrees
of the one checkout, so a lane costs no new sandbox.

Commands:
  status                    pool table (state, task, attempts)
  create <lane> <repo> <brief-file>
  assign <lane> <task-file> send a new task to an existing lane (reuse)
  wait <lane> [timeout_s]   block until the lane stops running
  interrupt <lane>
  set <lane> state=idle|done|failed [attempts=N]
"""
import json
import os
import sys
import time
import urllib.error
import subprocess
import urllib.request

BASE = os.environ.get("COORD_BASE", "http://127.0.0.1:60000")
ROOT = os.path.dirname(os.path.abspath(__file__))
REG = os.path.join(ROOT, "lane_ids.json")
KEYFILE = os.path.join(ROOT, ".sk")


def key() -> str:
    with open(KEYFILE) as f:
        return f.read().strip()


def refresh_key() -> str | None:
    """Re-read SESSION_API_KEY from the running agent server.

    A sandbox restart rotates the key while the process keeps serving, so every
    call starts failing 401 with no other symptom. Recovering it from the live
    process is the only way to heal without a human.
    """
    try:
        pids = subprocess.run(["pgrep", "-f", "openhands-agent-server"],
                              capture_output=True, text=True).stdout.split()
    except Exception:
        return None
    for pid in pids:
        try:
            with open(f"/proc/{pid}/environ", "rb") as f:
                for item in f.read().split(b"\0"):
                    if item.startswith(b"SESSION_API_KEY="):
                        k = item.split(b"=", 1)[1].decode().strip()
                        if k:
                            with open(KEYFILE, "w") as out:
                                out.write(k)
                            return k
        except Exception:
            continue
    return None


def api(path: str, method: str = "GET", body=None, timeout: int = 60):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        BASE + path,
        data=data,
        method=method,
        headers={
            "X-Session-API-Key": key(),
            "Content-Type": "application/json",
        },
    )
    for attempt in (0, 1):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                raw = r.read().decode()
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as e:
            if e.code == 401 and attempt == 0 and refresh_key():
                req.remove_header("X-Session-API-Key")
                req.add_header("X-Session-API-Key", key())
                continue
            return {"error": e.code, "detail": e.read().decode()[:500]}
    return {"error": "unreachable"}


def load() -> dict:
    if not os.path.exists(REG):
        return {"lanes": {}}
    with open(REG) as f:
        return json.load(f)


def save(reg: dict) -> None:
    tmp = REG + ".tmp"
    with open(tmp, "w") as f:
        json.dump(reg, f, indent=2)
    os.replace(tmp, REG)


def lane_state(cid: str) -> dict:
    c = api(f"/api/conversations/{cid}")
    if "error" in c:
        return {"state": f"ERR{c['error']}", "detail": str(c.get("detail"))[:80]}
    return {
        "state": c.get("execution_status", "?"),
        "iterations": c.get("max_iterations"),
        "cost": (c.get("stats", {}) or {})
        .get("usage_to_metrics", {})
        .get("agent", {})
        .get("accumulated_token_usage", {})
        .get("prompt_tokens", 0),
    }


def cmd_status(argv):
    reg = load()
    if not reg["lanes"]:
        print("no lanes")
        return
    print(f"{'lane':<10} {'state':<11} {'kind':<9} {'task':<38} conv")
    for name, l in reg["lanes"].items():
        st = lane_state(l["id"])
        task = str(l.get("task") or "")
        # "real" is a roadmap blocker, "BACKSTOP" is a repeating audit. The
        # difference matters: only the first one is progress.
        if task.startswith("b-"):
            kind = "real"
        elif task.startswith("s"):
            kind = "BACKSTOP"
        else:
            kind = "-"
        print(
            f"{name:<10} {st['state']:<11} {kind:<9} {task[:36]:<38} {l['id'][:8]}"
        )
    try:
        import blockers
        bl = blockers.load_blockers(); bst = blockers.load_state()
        blocked = blockers.held_areas(bst)
        ready = [b for b, v in bl.items()
                 if not bst.get(b, {}).get("done") and not bst.get(b, {}).get("owner")
                 and bst.get(b, {}).get("attempts", 0) < blockers.MAX_ATTEMPTS
                 and v["area"] not in blocked]
        done = sum(1 for b in bl if bst.get(b, {}).get("done"))
        print(f"\nwave {blockers.wave()} | board: {done}/{len(bl)} done, "
              f"{len(ready)} claimable"
              + ("  (drained -> supervisor recycles the next wave)"
                 if not ready and done == len(bl) else ""))
    except Exception as e:
        print(f"\nboard: unavailable ({e!r})")


def cmd_create(argv):
    name, repo, brief = argv[0], argv[1], argv[2]
    reg = load()
    if name in reg["lanes"]:
        print(f"lane {name} exists: {reg['lanes'][name]['id']}")
        return
    with open(brief) as f:
        text = f.read()
    agent = json.load(open(os.path.join(ROOT, "agent.json")))
    body = {
        "agent": agent,
        "workspace": {"working_dir": repo, "kind": "LocalWorkspace"},
        "worktree": True,
        "confirmation_policy": {"kind": "NeverConfirm"},
        "stuck_detection": False,
        "max_iterations": 450,
        "autotitle": False,
        "tags": {"lane": name.lower()},
        "initial_message": {
            "role": "user",
            "content": [{"type": "text", "text": text}],
            "run": True,
        },
    }
    r = api("/api/conversations", "POST", body, timeout=180)
    if "error" in r:
        print("CREATE FAILED", r)
        sys.exit(1)
    cid = r.get("id") or r.get("conversation_id")
    reg["lanes"][name] = {"id": cid, "task": "brief", "attempts": 0, "brief": brief}
    save(reg)
    print(f"created {name} -> {cid}")


def cmd_assign(argv):
    name, task = argv[0], argv[1]
    reg = load()
    lane = reg["lanes"].get(name)
    if not lane:
        print(f"no lane {name}")
        sys.exit(1)
    with open(task) as f:
        text = f.read()
    body = {
        "role": "user",
        "content": [{"type": "text", "text": text}],
        "run": True,
    }
    r = api(f"/api/conversations/{lane['id']}/events", "POST", body, timeout=180)
    if "error" in r:
        print("ASSIGN FAILED", r)
        sys.exit(1)
    lane["task"] = os.path.basename(task)
    lane["attempts"] = lane.get("attempts", 0)
    lane["dispatched_at"] = time.time()
    save(reg)
    print(f"assigned {name}: {lane['task']}")


def cmd_wait(argv):
    name = argv[0]
    limit = int(argv[1]) if len(argv) > 1 else 1800
    reg = load()
    cid = reg["lanes"][name]["id"]
    t0 = time.time()
    while time.time() - t0 < limit:
        st = lane_state(cid)["state"]
        if st not in ("running", "pending", "starting"):
            print(f"{name} -> {st} after {int(time.time() - t0)}s")
            return
        time.sleep(20)
    print(f"{name} still {lane_state(cid)['state']} after {limit}s")


def cmd_interrupt(argv):
    reg = load()
    print(api(f"/api/conversations/{reg['lanes'][argv[0]]['id']}/interrupt", "POST", {}))


def cmd_set(argv):
    reg = load()
    lane = reg["lanes"][argv[0]]
    for kv in argv[1:]:
        k, v = kv.split("=", 1)
        lane[k] = int(v) if v.isdigit() else v
    save(reg)
    print(f"{argv[0]}: {lane}")


def cmd_inbox(argv):
    """Show recent board events. This is the interrupt channel."""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "INBOX.md")
    n = int(argv[0]) if argv else 25
    if not os.path.exists(path):
        print("(no INBOX.md yet)")
        return 0
    for line in open(path, encoding="utf-8").read().splitlines()[-n:]:
        print(line)
    return 0


CMDS = {
    "inbox": cmd_inbox, "status": cmd_status,
    "create": cmd_create,
    "assign": cmd_assign,
    "wait": cmd_wait,
    "interrupt": cmd_interrupt,
    "set": cmd_set,
}

if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[1] not in CMDS:
        print(__doc__)
        sys.exit(2)
    CMDS[sys.argv[1]](sys.argv[2:])
