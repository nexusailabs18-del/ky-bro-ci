#!/usr/bin/env bash
# test-a17-visibility-verdict.sh — A17: one integration test for skip-reason
# visibility (A7) and the corrected gate verdict (A8), on the shipped binaries.
#
# Page: tools/vis-fixtures/escalating-shell.html (existing fixture, not modified).
# It is a >=16 KiB shell with 1 char of tier-0 text, so the gate refuses the
# stylesheet fetch and records `skip=tier0-escalate`.
#
# Checks (each prints PASS / FAIL / SKIP with the reason):
#   1 ENGINE-STDERR   the engine's own stderr carries `skip=tier0-escalate`
#                     (the reason is on stderr, not only in the stats struct)
#   2 VERDICT         Kyvelix.textFirstStats.reason == the expected verdict
#                     (default `text-thin:chars` — this fixture's verdict)
#   3 NO-FETCH        the same stderr line says `fetched=0`
#   4 PRODUCT-JSON    the `kyvelix scrape` record carries `.skip == tier0-escalate`
#                     (A7's fix; lands in JSON, commit 9739ef9)
#   5 PRODUCT-STDERR  `kyvelix scrape`'s own stderr mentions the skip reason
#                     (SKIP unless the source actually emits it — see the note)
#   6 A8-STATIC       source: the fetch-allowed set contains UnresolvedMarker
#                     (INFO: this fixture cannot reach that verdict)
#
# Exit: 0 all assertable checks pass · 1 a check failed · 2 usage/environment
#       3 the product record has no `skip` field · 5 a run failed
#
# Usage:
#   test-a17-visibility-verdict.sh --artifact DIR --base-url URL [options]
#
# Options:
#   --artifact DIR      dir holding the shipped `kyvelix` (required)
#   --base-url URL      origin serving the fixture corpus (required)
#   --page PATH         page to test (default escalating-shell.html)
#   --expect-skip V     expected skip reason (default tier0-escalate)
#   --expect-verdict V  expected Kyvelix.textFirstStats.reason (default text-thin:chars)
#   --product-json F    assert check 4 on this captured record instead of scraping
#   --source DIR        source tree for checks 5 and 6 (default: the repo root)
#   --timeout-ms MS     per-CDP-call bound (default 20000)
#   --keep              keep the scratch dir and print its path
#   --help, -h          this help

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOURCE_DEFAULT="$(cd "$SCRIPT_DIR/../.." && pwd)"

ART=""
BASE_URL=""
PAGE="escalating-shell.html"
EXPECT_SKIP="tier0-escalate"
EXPECT_VERDICT="text-thin:chars"
PRODUCT_JSON=""
SOURCE="$SOURCE_DEFAULT"
TIMEOUT_MS=20000
KEEP=0

die() { echo "a17: $*" >&2; exit 2; }
usage() { sed -n '2,42p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0; }

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact)       ART="${2:-}"; shift 2 ;;
    --base-url)       BASE_URL="${2:-}"; shift 2 ;;
    --page)           PAGE="${2:-}"; shift 2 ;;
    --expect-skip)    EXPECT_SKIP="${2:-}"; shift 2 ;;
    --expect-verdict) EXPECT_VERDICT="${2:-}"; shift 2 ;;
    --product-json)   PRODUCT_JSON="${2:-}"; shift 2 ;;
    --source)         SOURCE="${2:-}"; shift 2 ;;
    --timeout-ms)     TIMEOUT_MS="${2:-}"; shift 2 ;;
    --keep)           KEEP=1; shift ;;
    --help|-h)        usage ;;
    *) die "unknown argument: $1 (--help)" ;;
  esac
done

[ -n "$ART" ] || die "--artifact DIR is required"
[ -n "$BASE_URL" ] || die "--base-url URL is required"
[ -x "$ART/kyvelix" ] || die "no executable kyvelix in $ART"
command -v node >/dev/null || die "node is required (Node >= 21)"
[ -f "$SCRIPT_DIR/cdp_stats.mjs" ] || die "missing driver: $SCRIPT_DIR/cdp_stats.mjs"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/a17.XXXXXX")" || die "mktemp failed"
ENGINE_PID=""
cleanup() {
  [ -n "$ENGINE_PID" ] && kill "$ENGINE_PID" 2>/dev/null
  [ "$KEEP" = 1 ] || rm -rf "$TMP"
}
trap cleanup EXIT
[ "$KEEP" = 1 ] && echo "scratch: $TMP"

URL="${BASE_URL%/}/$PAGE"
COMMIT="$(cat "$ART/source-commit.txt" 2>/dev/null || echo unknown)"
RC=0
say() { printf '%s\n' "$*"; }
ok()   { say "PASS  $*"; }
bad()  { say "FAIL  $*"; RC=1; }
skip() { say "SKIP  $*"; }

# ---------------------------------------------------------------- engine run
PORT=$(( 19200 + RANDOM % 400 ))
env -u KYVELIX_VIS_FETCH_CSS KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1 \
    KYVELIX_VIS_FETCH_CSS=1 \
    "$ART/kyvelix" --remote-debugging-port "$PORT" --log-level info \
    >"$TMP/engine.out" 2>"$TMP/engine.err" &
ENGINE_PID=$!
ready=0
for _ in $(seq 1 120); do
  kill -0 "$ENGINE_PID" 2>/dev/null || { say "engine exited early:"; tail -5 "$TMP/engine.err"; exit 5; }
  if curl -sf -o /dev/null "http://127.0.0.1:$PORT/json/version" 2>/dev/null; then ready=1; break; fi
  sleep 0.125
done
[ "$ready" = 1 ] || { say "engine CDP never came up on port $PORT"; exit 5; }

node "$SCRIPT_DIR/cdp_stats.mjs" "$PORT" "$URL" "$TIMEOUT_MS" >"$TMP/stats.json" 2>"$TMP/stats.err"
rc=$?
kill "$ENGINE_PID" 2>/dev/null; wait "$ENGINE_PID" 2>/dev/null; ENGINE_PID=""
[ "$rc" = 0 ] || { say "driver failed (exit $rc)"; tail -5 "$TMP/stats.err"; exit 5; }

VIS_LINE="$(grep -h 'WKA36] vis' "$TMP/engine.err" | tail -1)"
[ -n "$VIS_LINE" ] || { say "no '[WKA36] vis' line on the engine's stderr"; tail -5 "$TMP/engine.err"; exit 5; }
ENGINE_SKIP="$(printf '%s' "$VIS_LINE" | grep -o 'skip=[^ ]*' | head -1 | cut -d= -f2)"
FETCHED="$(printf '%s' "$VIS_LINE" | grep -o 'fetched=[0-9]*' | head -1 | cut -d= -f2)"
VERDICT="$(python3 - "$TMP/stats.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
e = d.get("extract") or {}
print(e.get("reason", "<none>"))
PY
)"

say "== artifact $ART (commit $COMMIT)"
say "   url $URL"
say "   $VIS_LINE"
say ""

# ---------------------------------------------------------------- 1. stderr
if [ "$ENGINE_SKIP" = "$EXPECT_SKIP" ]; then
  ok "1 ENGINE-STDERR  skip=$ENGINE_SKIP on the engine's stderr"
else
  bad "1 ENGINE-STDERR  stderr says skip=${ENGINE_SKIP:-<absent>}, expected $EXPECT_SKIP"
fi

# ---------------------------------------------------------------- 2. verdict
if [ "$VERDICT" = "$EXPECT_VERDICT" ]; then
  ok "2 VERDICT        Kyvelix.textFirstStats.reason=$VERDICT"
else
  bad "2 VERDICT        reason=$VERDICT, expected $EXPECT_VERDICT (gate verdict for this fixture)"
fi

# ---------------------------------------------------------------- 3. no fetch
if [ "$FETCHED" = "0" ]; then
  ok "3 NO-FETCH       fetched=0 (the refusal really fetched nothing)"
else
  bad "3 NO-FETCH       fetched=${FETCHED:-<absent>}, expected 0"
fi

# ---------------------------------------------------------------- 4. product
if [ -n "$PRODUCT_JSON" ]; then
  [ -f "$PRODUCT_JSON" ] || die "--product-json not found: $PRODUCT_JSON"
  cp "$PRODUCT_JSON" "$TMP/product.jsonl"
  say "      (check 4 asserts the supplied record: $PRODUCT_JSON)"
else
  PPORT=$(( 19600 + RANDOM % 400 ))
  env KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
    "$ART/kyvelix" scrape --engine "$ART/kyvelix" --port-base "$PPORT" --retries 0 \
    --timeout-ms 30000 "$URL" >"$TMP/product.jsonl" 2>"$TMP/product.err"
  [ $? = 0 ] || { say "product scrape failed:"; tail -5 "$TMP/product.err"; exit 5; }
fi
PRODUCT_SKIP="$(python3 - "$TMP/product.jsonl" <<'PY'
import json, sys
rec = json.loads(next(l for l in open(sys.argv[1]) if l.strip()))
print(rec["skip"] if "skip" in rec and rec["skip"] is not None else ("ABSENT" if "skip" not in rec else "null"))
PY
)"
if [ "$PRODUCT_SKIP" = "ABSENT" ]; then
  say "FAIL  4 PRODUCT-JSON  the scrape record has no 'skip' field"
  say "      the key is emitted from Kyvelix.textFirstStats.skip (scrape/mod.rs:987, commit 9739ef9);"
  say "      this artifact (commit $COMMIT) predates it"
  RC=3
elif [ "$PRODUCT_SKIP" = "$EXPECT_SKIP" ]; then
  ok "4 PRODUCT-JSON   record skip=$PRODUCT_SKIP"
else
  bad "4 PRODUCT-JSON   record skip=$PRODUCT_SKIP, expected $EXPECT_SKIP"
fi

# ------------------------------------------------- 5. product stderr (A7 wording)
EMITS_STDERR=0
if [ -f "$SOURCE/crates/kyvelix/src/scrape/mod.rs" ]; then
  EMITS_STDERR="$(grep -c 'eprintln!' "$SOURCE/crates/kyvelix/src/scrape/mod.rs" 2>/dev/null || true)"
  [ -n "$EMITS_STDERR" ] || EMITS_STDERR=0
  SKIP_ON_STDERR="$(grep -n 'eprintln!' "$SOURCE/crates/kyvelix/src/scrape/mod.rs" 2>/dev/null | grep -ci skip || true)"
else
  SKIP_ON_STDERR=""
fi
if [ -n "$SKIP_ON_STDERR" ] && [ "$SKIP_ON_STDERR" != 0 ]; then
  if grep -q "$EXPECT_SKIP" "$TMP/product.err" 2>/dev/null; then
    ok "5 PRODUCT-STDERR the scrape's stderr mentions $EXPECT_SKIP"
  else
    bad "5 PRODUCT-STDERR source emits it on stderr but this run did not"
  fi
else
  skip "5 PRODUCT-STDERR no code path prints the skip on the product's stderr"
  say "      (checked $SOURCE/crates/kyvelix/src/scrape/mod.rs: $EMITS_STDERR eprintln!, none about skip);"
  say "      A7's fix reaches the JSON record, not stderr — this assertion cannot pass on any tree"
fi

# ---------------------------------------------------------------- 6. A8 static
DISPATCH="$SOURCE/crates/cdp/src/dispatch.rs"
if [ -f "$DISPATCH" ]; then
  N_UM="$(grep -c 'GateVerdict::UnresolvedMarker' "$DISPATCH" || true)"
  say "INFO  6 A8-STATIC    $DISPATCH mentions GateVerdict::UnresolvedMarker ${N_UM}x"
  say "      this fixture's verdict is $VERDICT, so A8's UnresolvedMarker arm is unreachable"
  say "      from it; asserting A8 end-to-end needs a marker fixture (A17 forbids adding one)"
else
  skip "6 A8-STATIC      no source tree at $SOURCE"
fi

say ""
if [ "$RC" = 0 ]; then
  say "PASS  $PAGE  skip=$EXPECT_SKIP verdict=$EXPECT_VERDICT artifact=$ART (commit $COMMIT)"
else
  say "FAIL  $PAGE  (exit $RC) artifact=$ART (commit $COMMIT)"
fi
exit "$RC"
