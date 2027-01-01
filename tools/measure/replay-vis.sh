#!/usr/bin/env bash
# replay-vis.sh — replay the vis-fetch corpus and compare against expectations.
#
# Usage:
#   replay-vis.sh --check [--profile baseline|gate2] --artifact DIR [PAGE ...] [options]
#
# Replays the corpus with tools/measure/vis-fetch-report.sh, then (with --check)
# compares every measured page/arm row against the selected expectation profile
# in tools/vis-fixtures/expectations.json. text_len and sheets_fetched must match
# exactly; fetch_ms must be within the row's tolerance_ms. Exit 0 clean, 1 drift.
#
# Options:
#   --check                 compare against expectations (else just print table)
#   --profile NAME          expectation block to check against: baseline|gate2
#                           (default baseline)
#   --expectations FILE     expectations JSON (default ../vis-fixtures/expectations.json)
#   --artifact DIR          dir containing the shipped `kyvelix` engine (required)
#   --base-url URL          reuse an already-running corpus server; if omitted a
#                           fresh serve.py is started and stopped for this run
#   --runs N                runs per (page, arm) (default 1)
#   --out DIR               where the harness writes report.tsv (default mktemp)
#   --pages "P1 P2 ..."     pages as one quoted string (in addition to positionals)
#   --sheet-delay-ms N      delay for slow-sheet.css/tier0-hides.css (default 200)
#   --primary-port N        serve.py primary port when starting a server (18080)
#   --alt-port N            serve.py alt port when starting a server (18081)
#   --fixtures-dir DIR      corpus dir (default ../vis-fixtures)
#   --help, -h              this help
#
# A `skip_reason` column is compared only when the harness emits it (harness2+);
# the baseline harness omits it, so skip_reason is recorded but not enforced there.

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HARNESS="$SCRIPT_DIR/vis-fetch-report.sh"
FIXTURES_DIR="$(cd "$SCRIPT_DIR/../vis-fixtures" 2>/dev/null && pwd || echo "$SCRIPT_DIR/../vis-fixtures")"
EXPECTATIONS="$FIXTURES_DIR/expectations.json"

CHECK=0
PROFILE="baseline"
ART=""
BASE_URL=""
RUNS=1
OUT=""
SHEET_DELAY_MS=200
PRIMARY_PORT=18080
ALT_PORT=18081
PAGES=()
SERVER_PID=""

die() { echo "replay-vis: $*" >&2; exit 2; }
usage() { awk 'NR>=2 { if (/^#/) { sub(/^# ?/, ""); print; next } else exit }' "${BASH_SOURCE[0]}"; exit 0; }

while [ $# -gt 0 ]; do
  case "$1" in
    --check)          CHECK=1; shift ;;
    --profile)        PROFILE="${2:-}"; shift 2 ;;
    --expectations)   EXPECTATIONS="${2:-}"; shift 2 ;;
    --artifact)       ART="${2:-}"; shift 2 ;;
    --base-url)       BASE_URL="${2:-}"; shift 2 ;;
    --runs)           RUNS="${2:-}"; shift 2 ;;
    --out)            OUT="${2:-}"; shift 2 ;;
    --pages)          read -r -a _p <<< "${2:-}"; PAGES+=("${_p[@]}"); shift 2 ;;
    --sheet-delay-ms) SHEET_DELAY_MS="${2:-}"; shift 2 ;;
    --primary-port)   PRIMARY_PORT="${2:-}"; shift 2 ;;
    --alt-port)       ALT_PORT="${2:-}"; shift 2 ;;
    --fixtures-dir)   FIXTURES_DIR="${2:-}"; shift 2 ;;
    --help|-h)        usage ;;
    --*)              die "unknown option: $1 (--help)" ;;
    *)                PAGES+=("$1"); shift ;;
  esac
done

case "$PROFILE" in baseline|gate2) ;; *) die "--profile must be baseline|gate2 (got '$PROFILE')" ;; esac
[ -n "$ART" ] || die "--artifact DIR is required"
[ -x "$HARNESS" ] || die "harness not found/executable: $HARNESS"
[ -f "$EXPECTATIONS" ] || die "expectations not found: $EXPECTATIONS"
[ "${#PAGES[@]}" -gt 0 ] || die "no pages given"

if [ -z "$BASE_URL" ]; then
  SRV="$FIXTURES_DIR/serve.py"
  [ -f "$SRV" ] || die "serve.py not found: $SRV"
  python3 "$SRV" --dir "$FIXTURES_DIR" --primary-port "$PRIMARY_PORT" --alt-port "$ALT_PORT" \
      --sheet-delay-ms "$SHEET_DELAY_MS" >"${TMPDIR:-/tmp}/replay-vis.serve.log" 2>&1 &
  SERVER_PID=$!
  trap '[ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null' EXIT
  BASE_URL="http://127.0.0.1:$PRIMARY_PORT"
  ok=0
  for _ in $(seq 1 50); do
    code="$(curl -s -o /dev/null -w '%{http_code}' "$BASE_URL/same-origin.html" 2>/dev/null || echo 000)"
    [ "$code" = "200" ] && { ok=1; break; }
    sleep 0.1
  done
  [ "$ok" = 1 ] || die "server did not come up on $BASE_URL"
fi

[ -n "$OUT" ] || OUT="$(mktemp -d "${TMPDIR:-/tmp}/replay-vis.XXXXXX")"
mkdir -p "$OUT"

echo "replay-vis: profile=$PROFILE artifact=$ART"
echo "replay-vis: base_url=$BASE_URL runs=$RUNS out=$OUT"

"$HARNESS" --artifact "$ART" --base-url "$BASE_URL" --runs "$RUNS" --out "$OUT" "${PAGES[@]}" \
  || die "harness failed"

TSV="$OUT/report.tsv"
[ -f "$TSV" ] || die "harness produced no report.tsv"

if [ "$CHECK" -eq 0 ]; then
  echo "replay-vis: (no --check) table only; see $OUT/report.md"
  exit 0
fi

python3 - "$EXPECTATIONS" "$PROFILE" "$TSV" <<'PY'
import csv, json, sys

exp_path, profile, tsv = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.load(open(exp_path))
if profile not in data or "pages" not in data[profile]:
    print(f"replay-vis: expectations has no profile '{profile}'", file=sys.stderr)
    sys.exit(2)
block = data[profile]["pages"]

drifts = 0
checked = 0
with open(tsv) as fh:
    r = csv.DictReader(fh, delimiter="\t")
    fields = r.fieldnames or []
    has_skip = "skip_reason" in fields
    for row in r:
        page = (row.get("page") or "").strip()
        arm = (row.get("arm") or "").strip()
        e = block.get(page, {}).get(arm)
        if e is None:
            print(f"replay-vis: DRIFT {page}/{arm}: no expectation in profile '{profile}'", file=sys.stderr)
            drifts += 1
            continue
        checked += 1
        try:
            tl = int(row["text_len"]); sh = int(row["sheets_fetched"]); fm = float(row["fetch_ms"])
        except Exception:
            print(f"replay-vis: DRIFT {page}/{arm}: missing numeric fields ({row})", file=sys.stderr)
            drifts += 1
            continue
        if tl != e["text_len"]:
            print(f"replay-vis: DRIFT {page}/{arm}: text_len expected {e['text_len']}, got {tl}", file=sys.stderr)
            drifts += 1
        if sh != e["sheets_fetched"]:
            print(f"replay-vis: DRIFT {page}/{arm}: sheets_fetched expected {e['sheets_fetched']}, got {sh}", file=sys.stderr)
            drifts += 1
        tol = float(e.get("tolerance_ms", 5))
        if abs(fm - float(e["fetch_ms"])) > tol:
            print(f"replay-vis: DRIFT {page}/{arm}: fetch_ms expected {e['fetch_ms']}±{tol:g}, got {fm}", file=sys.stderr)
            drifts += 1
        if has_skip:
            got = (row.get("skip_reason") or "").strip()
            if got == "-":
                got = ""
            want = (e.get("skip_reason") or "").strip()
            if got != want:
                print(f"replay-vis: DRIFT {page}/{arm}: skip_reason expected '{want}', got '{got}'", file=sys.stderr)
                drifts += 1

if drifts:
    print(f"replay-vis: {drifts} expectation drift(s) (profile '{profile}', {checked} entries checked)", file=sys.stderr)
    sys.exit(1)
print(f"replay-vis: expectations OK (profile '{profile}', {checked} page/arm entries checked)")
PY
exit $?
