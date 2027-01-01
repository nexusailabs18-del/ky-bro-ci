#!/usr/bin/env python3
"""Ask qwen to extend the backlog, validate what it returns, and land only what passes.

The model proposes; this script decides. Every item is checked structurally
(area, priority, body length, non-duplication) before it becomes a blocker file,
and each is written with `source: qwen` so a reviewer can tell them apart from
items written by hand.

    ./backlog_writer.py            # propose and land
    ./backlog_writer.py --dry-run  # propose and print, land nothing
"""
import json
import os
import re
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import blockers  # noqa: E402
import qwen  # noqa: E402

N_ITEMS = int(os.environ.get("BACKLOG_N", "5"))
DESTRUCTIVE = re.compile(
    r"\b(delete|deleting|prun\w*|rm -rf|force[- ]push)\b"
    r"|\bdrop\s+(?:the\s+)?(?:branch|branches|table|database|db)\b", re.I)
SAFE_CLAUSE = re.compile(r"do not delete|delete nothing|plan only|without deleting", re.I)
STOP = {"the","a","an","and","or","to","of","in","on","for","with","by","is","are",
        "be","it","its","this","that","so","as","at","from","into","not","no",
        "add","close","apply","verify","make","ship","run","then","all"}
AREAS = {"A": "textual correctness / visibility gate",
         "B": "measurement and cost",
         "C": "engine, JS backends, routing",
         "D": "records, infra, hygiene"}

COMMON = """Read `briefs/_common.md` first. Artifact: `/workspace/subagents/artifact-pin5/`
(`kyvelix` 89fe1fc3…, `kyvelix-scrape` 88463942…, commit fdf46541). Run it; never
build locally. Scope: ONE engine, text scraping only; media/rendering are
separate tasks. Every claim needs a re-runnable command and its output."""


def build_context():
    bl, st = blockers.load_blockers(), blockers.load_state()
    rows = []
    for bid, b in sorted(bl.items()):
        s = st.get(bid, {})
        state = "done" if s.get("done") else ("owned" if s.get("owner") else "open")
        title = ""
        path = os.path.join(HERE, "blockers", f"{bid}.md")
        if os.path.exists(path):
            for line in open(path, encoding="utf-8"):
                if line.lstrip().startswith("# "):
                    title = line.strip("# \n")
                    break
        rows.append(f"- {bid} [area {b['area']}, prio {b['priority']}, {state}] {title}")

    reports = []
    for lane in ("L1", "L2", "L3", "L4"):
        d = os.path.join(HERE, "lanes", lane)
        if not os.path.isdir(d):
            continue
        for f in sorted(os.listdir(d)):
            if f.startswith("REPORT-") and f.endswith(".md"):
                p = os.path.join(d, f)
                txt = open(p, encoding="utf-8", errors="replace").read()
                i = txt.find("## Verdict")
                if i >= 0:
                    reports.append(f"- {lane}/{f}: " + " ".join(txt[i:i + 400].split("\n")[1:3]).strip()[:280])
    return rows, reports


PROMPT = """You are the backlog planner for the KYVELIX text-scraping engine (Rust).

Product scope, binding: ONE engine, product focus is TEXT SCRAPING. Extraction mode
skips media; CSS matters only where it hides content or drives JS.

EXISTING BACKLOG (do not duplicate any of these):
{rows}

WHAT THE LANES ALREADY FOUND:
{reports}

Propose exactly {n} NEW backlog items that move the product toward a release.
Rules:
- Each item must be one concrete, verifiable task, not a theme.
- Prefer closing correctness gaps over adding features.
- Areas: A = textual correctness/visibility, B = measurement/cost, C = engine/JS
  backends/routing, D = records/infra/hygiene.
- priority 0 = blocks release, 1 = should ship, 2 = nice to have.
- The body must state what to do, what evidence proves it, and what NOT to change.

Reply with a JSON array and nothing else. Each element:
{{"area":"A|B|C|D","priority":0-2,"title":"short imperative title",
  "body":"3-6 sentences: what to do, the evidence required, the constraints."}}
"""


def parse(text):
    t = text.strip()
    t = re.sub(r"^```(?:json)?|```$", "", t, flags=re.M).strip()
    i, j = t.find("["), t.rfind("]")
    if i < 0 or j < 0:
        raise ValueError("no JSON array in reply")
    return json.loads(t[i:j + 1])


def words(text):
    """Content words of a title, for near-duplicate detection."""
    return {w for w in re.findall(r"[a-z0-9]+", text.lower()) if w not in STOP and len(w) > 2}


def validate(items, existing_titles):
    ok, rejected = [], []
    for it in items:
        why = None
        area = str(it.get("area", "")).strip().upper()[:1]
        title = str(it.get("title", "")).strip()
        body = str(it.get("body", "")).strip()
        try:
            prio = int(it.get("priority"))
        except Exception:
            prio = None
        if area not in AREAS:
            why = f"bad area {it.get('area')!r}"
        elif prio is None or not 0 <= prio <= 5:
            why = f"bad priority {it.get('priority')!r}"
        elif len(title) < 12:
            why = "title too short"
        elif len(body) < 120:
            why = f"body too short ({len(body)} chars)"
        elif any(t.lower()[:40] == title.lower()[:40] for t in existing_titles):
            why = "duplicate of an existing item"
        elif existing_titles and max(
                len(words(title) & words(t)) / max(1, min(len(words(title)), len(words(t))))
                for t in existing_titles) > 0.5:
            why = "near-duplicate of an existing item (shares > 50% of its words)"
        elif DESTRUCTIVE.search(title + " " + body) and not SAFE_CLAUSE.search(body):
            why = ("asks for a destructive action (delete/prune/force-push); "
                   "the operator approves those, not an item")
        if why:
            rejected.append((title or "<untitled>", why))
        else:
            ok.append({"area": area, "priority": prio, "title": title, "body": body})
    return ok, rejected


def next_id(area, bl):
    nums = [int(b[1:]) for b in bl if b.startswith(area) and b[1:].isdigit()]
    return f"{area}{(max(nums) + 1) if nums else 1}"


def main():
    dry = "--dry-run" in sys.argv
    rows, reports = build_context()
    bl, _ = blockers.load_blockers(), blockers.load_state()
    titles = []
    for bid in bl:
        p = os.path.join(HERE, "blockers", f"{bid}.md")
        if os.path.exists(p):
            for line in open(p, encoding="utf-8"):
                if line.lstrip().startswith("# "):
                    titles.append(line.strip("# \n"))
                    break

    prompt = PROMPT.format(rows="\n".join(rows), reports="\n".join(reports) or "- none yet",
                           n=N_ITEMS)
    reply = qwen.ask(prompt)
    items = parse(reply)
    ok, rejected = validate(items, titles)

    print(f"qwen proposed {len(items)}; {len(ok)} accepted, {len(rejected)} rejected")
    for title, why in rejected:
        print(f"  REJECTED {title[:50]!r}: {why}")

    stamp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    for it in ok:
        bid = next_id(it["area"], bl)
        bl[bid] = {"area": it["area"], "priority": it["priority"], "report": f"lanes/L1/REPORT-{bid.lower()}.md"}
        path = os.path.join(HERE, "blockers", f"{bid}.md")
        if dry:
            print(f"  [dry] {bid} area={it['area']} prio={it['priority']} {it['title']}")
            continue
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(f"area: {it['area']}\npriority: {it['priority']}\n"
                     f"report: {bl[bid]['report']}\nrepeat: never\nsource: qwen ({stamp})\n\n"
                     f"{COMMON}\n\n# {bid} — {it['title']} (area {it['area']})\n\n{it['body']}\n")
        print(f"  ADDED {bid} area={it['area']} prio={it['priority']} {it['title']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
