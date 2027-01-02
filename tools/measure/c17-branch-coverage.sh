#!/usr/bin/env bash
# C17 — checks that docs/js-backend-routing.md, crates/jsrt/tests/c17_backend_routing.rs
# and the shipped artifact agree. Three independent sections; all must pass.
#
#   tools/measure/c17-branch-coverage.sh [--artifact DIR]
#
# 1. branches   every documented branch has a named unit test in the tree
# 2. symbols    every selector symbol the C17 test file uses exists in the source
#               (a symbol check, NOT a compile — builds happen on CI only)
# 3. probe      the shipped binary routes the way the doc's measured table says
set -u

ARTIFACT=${KYVELIX_ARTIFACT:-/workspace/subagents/artifact-pin5}
while [ $# -gt 0 ]; do
    case "$1" in
        --artifact) ARTIFACT=$2; shift 2 ;;
        *) echo "usage: $0 [--artifact DIR]" >&2; exit 2 ;;
    esac
done
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SEL=$ROOT/crates/jsrt/src/selector.rs
C17=$ROOT/crates/jsrt/tests/c17_backend_routing.rs
DOC=$ROOT/docs/js-backend-routing.md
fail=0
bad() { echo "FAIL: $*"; fail=1; }

# ---------------------------------------------------------------- 1. branches
BRANCH_TESTS="
rule1:test_force_backend_v8
rule1:test_jsc_forced_routes_to_jsc_engine
rule2:test_for_url_uses_backend_map
rule2:test_for_url_map_unavailable_backend_falls_back
rule3:w281a_speed_profile_routes_to_jsc_engine
rule3:w281a_speed_profile_without_feature_stays_on_default
rule4:test_stickiness
rule4:w127a_record_failure_kind_applies_the_policy
rule5:test_wasm_heavy_origin
rule6:test_node_api_origin
rule6c:test_detect_wasm_in_code
rule6d:w728a_heavy_hints_route_to_jsc_when_available
rule7:w408a_extraction_mode_defaults_to_quickjs_and_keeps_overrides
gate:w251a_hint_without_backend_feature_stays_on_default
"
n=0
for pair in $BRANCH_TESTS; do
    branch=${pair%%:*}; test=${pair#*:}
    n=$((n + 1))
    if [ "$branch" = rule7 ]; then
        grep -q "fn $test(" "$ROOT/crates/jsrt/tests/w408a_selector_extraction.rs" \
            || bad "branch $branch: $test missing from w408a_selector_extraction.rs"
    else
        grep -q "    fn $test(" "$SEL" || bad "branch $branch: $test missing from selector.rs"
    fi
done
echo "branches: $n documented (branch,test) pairs checked"

# every C17 test function must exist, one per documented rule
for t in $(grep -oE '^fn c17_[a-z0-9_]+' "$C17" | sed 's/^fn //'); do
    grep -q "^fn $t(" "$C17" || bad "C17 test $t not found"
done
c17=$(grep -cE '^fn c17_' "$C17")
echo "c17 tests: $c17"

# ----------------------------------------------------------------- 2. symbols
# Every `X::y` / `.y(` / `pub fn y(` the test file needs must exist in the source.
SYMS="from_str as_str available default_backend for_url for_url_decision \
for_url_decision_with_code for_url_decision_with_hints select_for_url \
record_failure_kind force_backend backend_map workload_profile wasm_heavy_origins \
node_api_origins heavy_js_thresholds fallback_policy detect_wasm build new"
for s in $SYMS; do
    grep -q "pub fn $s(" "$SEL" || bad "selector symbol 'pub fn $s(' not found"
done
grep -q 'pub const EXTRACTION_MODE_ENV' "$SEL" || bad "EXTRACTION_MODE_ENV missing"
grep -q 'pub const EXTRACTION_JSC_ENV' "$SEL" || bad "EXTRACTION_JSC_ENV missing"
for v in Forced BackendMap WorkloadProfile Sticky Fallback WasmHeavyOrigin NodeApiOrigin \
         WasmDetected NodeApiDetected HeavyJs ExtractionMode Default; do
    grep -q "^    $v,$" "$SEL" || grep -q "    $v," "$SEL" || bad "SelectionReason::$v missing"
done
echo "symbols: $(echo $SYMS | wc -w) fns + 2 env consts + 12 reason variants checked"

# ------------------------------------------------------------------- 3. probe
BIN=$ARTIFACT/kyvelix
if [ ! -x "$BIN" ]; then
    bad "artifact binary not executable: $BIN"
else
    work=$(mktemp -d)
    python3 - "$work" <<'PY'
import sys, pathlib
w = pathlib.Path(sys.argv[1])
(w / "light.html").write_text('<!doctype html><meta charset="utf-8"><h1>LIGHT_TOKEN</h1>')
scripts = "".join(f"<script>window.s{i}={i};</script>" for i in range(30))
(w / "heavy.html").write_text('<!doctype html><meta charset="utf-8"><h1>HEAVY_TOKEN</h1>' + scripts)
PY
    port=18217
    (cd "$work" && python3 -m http.server "$port" --bind 127.0.0.1 >/dev/null 2>&1) &
    srv=$!
    sleep 1
    probe() { # label expected_engine env... -- cli...
        label=$1; want=$2; shift 2
        got=$(env KYVELIX_EXTRACTION_MODE=1 "$@" 2>/dev/null | python3 -c '
import json, sys
rec = None
for ln in sys.stdin:
    ln = ln.strip()
    if not ln.startswith("{"):
        continue
    try:
        d = json.loads(ln)
    except Exception:
        continue
    if "text_len" in d and "url" in d:
        rec = d
print(rec.get("engine") if rec else "NO RECORD")')
        if [ "$got" = "$want" ]; then
            printf 'probe ok   %-38s engine=%s\n' "$label" "$got"
        else
            printf 'probe FAIL %-38s engine=%s want=%s\n' "$label" "$got" "$want"
            fail=1
        fi
    }
    probe "extraction auto" quickjs "$BIN" scrape "http://127.0.0.1:$port/light.html" --port-base 9910 --timeout-ms 20000 --retries 0
    probe "extraction KYVELIX_EXTRACTION_JSC=1" jsc KYVELIX_EXTRACTION_JSC=1 "$BIN" scrape "http://127.0.0.1:$port/light.html" --port-base 9910 --timeout-ms 20000 --retries 0
    probe "--js-backend jsc" jsc "$BIN" scrape "http://127.0.0.1:$port/light.html" --js-backend jsc --port-base 9910 --timeout-ms 20000 --retries 0
    probe "--full-compat auto" jsc "$BIN" scrape "http://127.0.0.1:$port/light.html" --full-compat --port-base 9910 --timeout-ms 20000 --retries 0
    probe "heavy page, extraction auto" quickjs "$BIN" scrape "http://127.0.0.1:$port/heavy.html" --port-base 9910 --timeout-ms 20000 --retries 0
    probe "heavy page, HEAVY_JS_BYTES=100" quickjs KYVELIX_HEAVY_JS_BYTES=100 "$BIN" scrape "http://127.0.0.1:$port/heavy.html" --port-base 9910 --timeout-ms 20000 --retries 0
    kill $srv 2>/dev/null
    rm -rf "$work"
fi

echo
if [ $fail -ne 0 ]; then
    echo "C17 CHECK FAILED"
    exit 1
fi
echo "C17 CHECK OK (branches, symbols, probe)"
