#!/usr/bin/env bash
# test-a15-tier0-escalate.sh — A4 integration test: is the tier-0 skip reason
# observable to an operator through the PUBLIC scrape output?
#
# Drives the shipped binaries only (no cargo, no rebuild). For one page that the
# visibility gate refuses to fetch (default: escalating-shell.html) it asserts
# three surfaces agree:
#
#   1. PRODUCT  `kyvelix scrape` JSONL record carries  "skip": "tier0-escalate"
#               (KYVELIX-WKA163; HEAD emits it at crates/kyvelix/src/scrape/mod.rs:987)
#   2. HARNESS  tools/measure/vis-fetch-report.sh prints skip_reason=tier0-escalate
#               on the `on` arm and skip_reason=disabled on the `off` arm
#   3. GROUND   the engine's own `[WKA36] vis ... skip=` stderr line (the value
#               both surfaces above are supposed to forward) says the same
#
# Exit codes:
#   0  pass
#   1  a surface disagrees with the expected value
#   2  usage / environment error
#   3  the product record has no `skip` field at all (the artifact predates
#      WKA163 emission, or the field was removed)
#   4  the harness has no `skip_reason` column (or it is empty)
#   5  a run failed (scrape error, harness error, no vis line)
#
# Usage:
#   test-a15-tier0-escalate.sh --artifact DIR --base-url URL [options]
#
# Options:
#   --artifact DIR   dir holding the shipped `kyvelix` (required)
#   --base-url URL   origin serving the fixture corpus (required)
#   --page PATH      page to test (default escalating-shell.html)
#   --expect VALUE   expected skip reason (default tier0-escalate)
#   --harness PATH   harness to test (default ../measure/vis-fetch-report.sh
#                    next to this script)
#   --product-json FILE
#                    assert the PRODUCT surface on this captured record instead
#                    of running `kyvelix scrape` (needed for an artifact built
#                    before 9739ef9, which cannot emit the key)
#   --no-control     pass --no-control through to the harness
#   --keep           keep the scratch dir and print its path
#   --selftest       prove the assertions FAIL when the field/column is removed
#                    or wrong (re-runs this script with A15_SELFTEST=strip|wrong|
#                    column and checks the exit code: 3 / 1 / 4)
#   --help, -h       this help

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

ART=""
BASE_URL=""
PAGE="escalating-shell.html"
EXPECT="tier0-escalate"
HARNESS="$SCRIPT_DIR/vis-fetch-report.sh"
PRODUCT_JSON=""
NO_CONTROL=0
KEEP=0
SELFTEST=0
# A15_SELFTEST (strip|wrong|column) mutates one surface at the point of
# assertion. Only --selftest sets it; it can never make a real run pass.
SELFTEST_MODE="${A15_SELFTEST:-}"

die() { echo "a15: $*" >&2; exit 2; }
usage() { sed -n '2,45p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0; }

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact)   ART="${2:-}"; shift 2 ;;
    --base-url)   BASE_URL="${2:-}"; shift 2 ;;
    --page)       PAGE="${2:-}"; shift 2 ;;
    --expect)     EXPECT="${2:-}"; shift 2 ;;
    --harness)    HARNESS="${2:-}"; shift 2 ;;
    --product-json) PRODUCT_JSON="${2:-}"; shift 2 ;;
    --no-control) NO_CONTROL=1; shift ;;
    --keep)       KEEP=1; shift ;;
    --selftest)   SELFTEST=1; shift ;;
    --help|-h)    usage ;;
    *) die "unknown argument: $1 (--help)" ;;
  esac
done

if [ "$SELFTEST" = 1 ]; then
  rc_all=0
  run_case() {
    local mode="$1" want="$2" label="$3"
    local args=(--artifact "$ART" --base-url "$BASE_URL" --page "$PAGE"
                --expect "$EXPECT" --harness "$HARNESS")
    [ -n "$PRODUCT_JSON" ] && args+=(--product-json "$PRODUCT_JSON")
    [ "$NO_CONTROL" = 1 ] && args+=(--no-control)
    local log="${TMPDIR:-/tmp}/a15-selftest-$mode.log"
    A15_SELFTEST="$mode" "$0" "${args[@]}" > "$log" 2>&1
    local got=$?
    if [ "$got" = "$want" ]; then
      printf 'ok   selftest %-6s exit=%s (want %s): %s\n' "$mode" "$got" "$want" "$label"
    else
      printf 'FAIL selftest %-6s exit=%s (want %s): %s — see %s\n' "$mode" "$got" "$want" "$label" "$log"
      rc_all=1
    fi
  }
  run_case strip  3 "a record without .skip fails with exit 3"
  run_case wrong  1 "a record with the wrong .skip fails with exit 1"
  run_case column 4 "a harness report without skip_reason fails with exit 4"
  [ "$rc_all" = 0 ] && echo "SELFTEST PASS" || echo "SELFTEST FAIL"
  exit "$rc_all"
fi

[ -n "$ART" ] || die "--artifact DIR is required"
[ -n "$BASE_URL" ] || die "--base-url URL is required"
[ -x "$ART/kyvelix" ] || die "no executable kyvelix in $ART"
[ -f "$HARNESS" ] || die "harness not found: $HARNESS"
command -v python3 >/dev/null || die "python3 is required"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/a15.XXXXXX")" || die "mktemp failed"
cleanup() { [ "$KEEP" = 1 ] || rm -rf "$TMP"; }
trap cleanup EXIT
[ "$KEEP" = 1 ] && echo "scratch: $TMP"

URL="${BASE_URL%/}/$PAGE"
COMMIT="$(cat "$ART/source-commit.txt" 2>/dev/null || echo unknown)"
say() { printf '%s\n' "$*"; }

# ---------------------------------------------------------------- 1. PRODUCT
say "== 1. product surface: kyvelix scrape -> JSONL .skip"
if [ -n "$PRODUCT_JSON" ]; then
  [ -f "$PRODUCT_JSON" ] || die "--product-json not found: $PRODUCT_JSON"
  cp "$PRODUCT_JSON" "$TMP/product.jsonl"
  say "   (asserting the supplied record: $PRODUCT_JSON)"
else
  PORT=$(( 20000 + RANDOM % 2000 ))
  env KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
    "$ART/kyvelix" scrape --engine "$ART/kyvelix" --port-base "$PORT" --retries 0 \
    --timeout-ms 30000 "$URL" > "$TMP/product.jsonl" 2> "$TMP/product.err"
  rc=$?
  [ "$rc" = 0 ] || { say "FAIL(run): 'kyvelix scrape' exited $rc"; tail -5 "$TMP/product.err"; exit 5; }
fi
[ -s "$TMP/product.jsonl" ] || { say "FAIL(run): 'kyvelix scrape' wrote no JSONL"; exit 5; }

PRODUCT_SKIP="$(A15_SELFTEST="$SELFTEST_MODE" python3 - "$TMP/product.jsonl" <<'PY'
import json, os, sys
line = next((l for l in open(sys.argv[1]) if l.strip()), "")
try:
    rec = json.loads(line)
except Exception as e:
    print("PARSE-ERROR", e); raise SystemExit(0)
mode = os.environ.get("A15_SELFTEST", "")
if mode == "strip":
    rec.pop("skip", None)
elif mode == "wrong":
    rec["skip"] = "some-other-reason"
if "skip" not in rec:
    print("ABSENT"); raise SystemExit(0)
print(rec["skip"] if rec["skip"] is not None else "null")
PY
)"
if [ "$PRODUCT_SKIP" = "ABSENT" ]; then
  say "FAIL(product): the scrape record has no 'skip' field."
  say "  artifact : $ART (commit $COMMIT)"
  say "  expected : \"skip\": \"$EXPECT\""
  say "  keys seen: $(python3 -c 'import json,sys;print(", ".join(sorted(json.loads(next(l for l in open(sys.argv[1]) if l.strip())))))' "$TMP/product.jsonl")"
  say "  the engine's own stderr line for this page is the ground truth (check 3)."
  say "  HEAD emits the field at crates/kyvelix/src/scrape/mod.rs:987 from Kyvelix.textFirstStats.skip"
  exit 3
fi
[ "$PRODUCT_SKIP" = "$EXPECT" ] || { say "FAIL(product): skip=\"$PRODUCT_SKIP\", expected \"$EXPECT\""; exit 1; }
say "ok   product  skip=\"$PRODUCT_SKIP\""

# ---------------------------------------------------------------- 2. HARNESS
say "== 2. harness surface: vis-fetch-report.sh -> skip_reason column"
HARGS=(--artifact "$ART" --base-url "$BASE_URL" --out "$TMP/harness" --runs 1)
[ "$NO_CONTROL" = 1 ] && HARGS+=(--no-control)
bash "$HARNESS" "${HARGS[@]}" "$PAGE" > "$TMP/harness.out" 2>&1
rc=$?
[ "$rc" = 0 ] || { say "FAIL(run): harness exited $rc"; tail -8 "$TMP/harness.out"; exit 5; }
[ -f "$TMP/harness/report.tsv" ] || { say "FAIL(run): harness wrote no report.tsv"; exit 5; }

read -r HARNESS_ON HARNESS_OFF COLSTATE <<EOF
$(A15_SELFTEST="$SELFTEST_MODE" python3 - "$TMP/harness/report.tsv" "$PAGE" <<'PY'
import os, sys
path, page = sys.argv[1], sys.argv[2]
rows = [l.rstrip("\n").split("\t") for l in open(path) if l.strip()]
hdr = rows[0]
if "skip_reason" not in hdr:
    print("NOCOL NOCOL NOCOL"); raise SystemExit(0)
i = hdr.index("skip_reason")
if os.environ.get("A15_SELFTEST") == "column":
    for r in rows[1:]:
        if len(r) > i:
            r[i] = ""
got = {"on": None, "off": None}
for r in rows[1:]:
    if r and r[0] == page and r[1] in got:
        got[r[1]] = r[i]
print((got["on"] if got["on"] is not None else "MISSING"),
      (got["off"] if got["off"] is not None else "MISSING"), "OK")
PY
)
EOF
if [ "$COLSTATE" = "NOCOL" ]; then
  say "FAIL(harness): report.tsv has no 'skip_reason' column."
  say "  header: $(head -1 "$TMP/harness/report.tsv")"
  exit 4
fi
if [ -z "$HARNESS_ON" ] || [ -z "$HARNESS_OFF" ]; then
  say "FAIL(harness): the 'skip_reason' column is empty (on=\"$HARNESS_ON\" off=\"$HARNESS_OFF\")."
  exit 4
fi
[ "$HARNESS_ON" = "$EXPECT" ]  || { say "FAIL(harness): on-arm skip_reason=\"$HARNESS_ON\", expected \"$EXPECT\""; exit 1; }
[ "$HARNESS_OFF" = "disabled" ] || { say "FAIL(harness): off-arm skip_reason=\"$HARNESS_OFF\", expected \"disabled\""; exit 1; }
say "ok   harness  on=$HARNESS_ON off=$HARNESS_OFF"

# ---------------------------------------------------------------- 3. GROUND TRUTH
say "== 3. engine ground truth: [WKA36] vis line in the harness run dir"
ENGINE_ERR="$TMP/harness/runs/$PAGE.on.1.engine.err"
[ -f "$ENGINE_ERR" ] || { say "FAIL(run): no engine stderr at $ENGINE_ERR"; exit 5; }
ENGINE_SKIP="$(grep -o 'skip=[^ ]*' "$ENGINE_ERR" | head -1 | cut -d= -f2)"
[ -n "$ENGINE_SKIP" ] || { say "FAIL(run): no 'skip=' in the engine vis line"; exit 5; }
[ "$ENGINE_SKIP" = "$EXPECT" ] || { say "FAIL(engine): vis line says skip=$ENGINE_SKIP, expected $EXPECT"; exit 1; }
say "ok   engine   skip=$ENGINE_SKIP"

# ---------------------------------------------------------------- 4. CROSS
say "== 4. cross-surface agreement"
[ "$PRODUCT_SKIP" = "$HARNESS_ON" ] && [ "$HARNESS_ON" = "$ENGINE_SKIP" ] \
  || { say "FAIL(cross): product=\"$PRODUCT_SKIP\" harness=\"$HARNESS_ON\" engine=\"$ENGINE_SKIP\""; exit 1; }
say "ok   cross    product == harness == engine == \"$EXPECT\""

say ""
say "PASS  $PAGE  skip=$EXPECT  artifact=$ART (commit $COMMIT)"
exit 0
