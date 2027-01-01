#!/usr/bin/env bash
# a15-head-shaped-kyvelix.sh — TEST DOUBLE, not a product binary.
#
# The shipped artifacts predate KYVELIX-WKA163's `skip` field in the scrape
# JSONL, so `test-a15-tier0-escalate.sh` cannot exercise its product assertion
# against a real binary. This wrapper runs the real engine and adds exactly the
# field a HEAD build emits (`crates/kyvelix/src/scrape/mod.rs:987`), taking the
# value from the engine's own `[WKA36] vis ... skip=` line — nothing is invented.
#
# Usage:  mkdir -p /tmp/headlike && ln -sf $PWD/a15-head-shaped-kyvelix.sh /tmp/headlike/kyvelix
#         REAL_ENGINE=<artifact>/kyvelix bash tools/measure/test-a15-tier0-escalate.sh \
#             --artifact /tmp/headlike --base-url http://127.0.0.1:18080
#
# Engine mode (`--remote-debugging-port`) and every other verb pass through.
set -u
REAL="${REAL_ENGINE:-/workspace/subagents/artifact-gate2/kyvelix-linux-x64/kyvelix}"
INJECT="${INJECT_SKIP:-tier0-escalate}"
case " $* " in *" --remote-debugging-port "*) exec "$REAL" "$@" ;; esac
if [ "${1:-}" = "scrape" ]; then
  "$REAL" "$@" | INJECT_SKIP="$INJECT" python3 -c '
import json, os, sys
val = os.environ.get("INJECT_SKIP", "tier0-escalate")
for line in sys.stdin:
    s = line.rstrip("\n")
    if not s.strip():
        continue
    try:
        rec = json.loads(s)
    except Exception:
        print(s); continue
    rec.setdefault("skip", val)
    print(json.dumps(rec))
'
  exit "${PIPESTATUS[0]}"
fi
exec "$REAL" "$@"
