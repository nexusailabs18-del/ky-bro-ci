# JS backend routing — what `--js-backend auto` actually does

`kyvelix scrape --js-backend auto` (the default) does **not** mean "pick any
engine". It walks a fixed, ordered list of rules in
`BackendSelector::decide_for` (`crates/jsrt/src/selector.rs`) and the first rule
that matches wins. Every decision carries a `SelectionReason`, and the scrape
record exposes the outcome as `engine` (what ran) and `engine_reason` (why).

This page is the tree. `crates/jsrt/tests/c17_backend_routing.rs` is the same
tree as executable assertions, one test per rule.

## Outcomes

| outcome | when |
|---|---|
| **QuickJS** | extraction mode (the product path) and nothing explicit says otherwise; also the always-compiled fallback for every other rule |
| **JSC** | `--js-backend jsc`, a `--backend-map` rule, the `speed` workload profile, `KYVELIX_EXTRACTION_JSC=1`, the heavy-JS hint, or the build default outside extraction mode |
| **no JS engine at all** | **does not exist.** `BackendKind` has no `none` variant and `BackendKind::from_str("none")` returns `None`; `--js-backend` accepts only `auto`, `quickjs`, `jsc`, `v8`, `node`, `bun`, `aot`. What operators see as "no JS" is an *execution* state, not a routing state — a tier-0 page is answered from the static DOM, `engine_reason` reads `tier-0 text-first (no JS executed)` (`docs/scrape-cli.md` §records), and the selector still names the engine that *would* run |

## The tree (first match wins)

| # | rule | `SelectionReason` | gate | knob |
|---|---|---|---|---|
| 1 | forced backend | `Forced` | **not** gated — explicit intent is recorded as-is | `--js-backend quickjs\|jsc\|v8\|…` |
| 2 | `--backend-map` pattern matches the URL | `BackendMap` | if the mapped backend is not compiled in: warn once, fall through | `--backend-map` file |
| 3 | workload profile preset (`speed` → JSC, `memory`/`scale` → QuickJS) | `WorkloadProfile` | availability | `SelectorConfigBuilder::workload_profile` |
| 4 | sticky per-origin record | `Sticky` (or `Fallback` if a runtime fallback was recorded) | — | previous decision for the same origin |
| 5 | WASM-heavy origin list | `WasmHeavyOrigin` | availability | config list |
| 6 | Node-API origin list | `NodeApiOrigin` | availability | config list |
| 6b | Bun-API origin list | `BunApiOrigin` | availability | config list |
| 6c | code detectors (`WebAssembly…`, `require(`/`node:`) | `WasmDetected` / `NodeApiDetected` | availability | opt-in flags |
| 6d | heavy-JS `SelectionHints` | `HeavyJs` | availability of JSC | `KYVELIX_HEAVY_JS`, `KYVELIX_HEAVY_JS_BYTES` (default 200 KiB), `KYVELIX_HEAVY_JS_SCRIPTS` (default 20) |
| 7 | **extraction mode and JSC not opted in** | `ExtractionMode` | — | `KYVELIX_EXTRACTION_MODE` truthy, `KYVELIX_EXTRACTION_JSC` unset/`0` |
| 7' | build default (outside extraction mode) | `Default` | — | JSC when `backend-jsc` is compiled in and works, else QuickJS |

Rules 3–6d are *automatic* overrides and pass through the availability gate:
a hint naming a backend this build cannot run is skipped with one warning and
the decision falls through — it never names an engine the process cannot start.

`KYVELIX_EXTRACTION_JSC=1` is not a rule of its own: it disables the
extraction-mode shortcut at step 7, so the build default (JSC) applies. Any
explicit rule above it (1, 2, 3) still wins.

## Measured on the shipped artifact (`artifact-pin5`, commit `fdf46541`)

Fixture site: two pages served locally — `light.html` (no scripts) and
`heavy.html` (30 inline `<script>`); command shape
`KYVELIX_EXTRACTION_MODE=1 kyvelix scrape <url> --port-base 9900 --timeout-ms 20000 --retries 0`.

| invocation | `engine` | `engine_reason` | `text_len` |
|---|---|---|---|
| extraction, `auto` | **quickjs** | `auto-selected` | 18 |
| extraction, `KYVELIX_EXTRACTION_JSC=1` | **jsc** | `auto-selected` | 18 |
| extraction, `--js-backend jsc` | **jsc** | `forced by --js-backend jsc` | 18 |
| `--full-compat` (non-extraction), `auto` | **jsc** | `auto-selected` | 18 |
| heavy page (30 scripts), extraction `auto` | **quickjs** | `auto-selected` | 415 |
| heavy page, `KYVELIX_HEAVY_JS_BYTES=100` | **quickjs** | `auto-selected` | 415 |
| heavy page, `KYVELIX_HEAVY_JS_SCRIPTS=2` | **quickjs** | `auto-selected` | 415 |
| 300 KiB inline script, extraction `auto` | **quickjs** | `auto-selected` | 9 |
| 300 KiB inline script, `--full-compat` | **jsc** | `auto-selected` | 9 |

Two consequences an operator should know:

* In extraction mode the only things that put the product path on JSC are
  explicit: `--js-backend jsc`, a backend map, the `speed` profile, or
  `KYVELIX_EXTRACTION_JSC=1`.
* **The heavy-JS hint (6d) does not fire on this artifact's extraction path**
  even with its thresholds lowered to 2 scripts / 100 bytes; outside extraction
  mode the outcome is JSC anyway, so the hint is unobservable there too. The
  `--js-backend` row in `docs/scrape-cli.md` still describes `auto` as
  "extraction-mode default (QuickJS) plus the heavy-JS hint" — measured, that
  "plus" does not apply to this artifact.

## Which test proves which rule (HEAD `2705c03`, `crates/jsrt/src/selector.rs`)

| rule | unit test |
|---|---|
| 1 forced | `test_force_backend_v8` :4084, `test_jsc_forced_routes_to_jsc_engine` :4605, `w251a_forced_backend_is_not_gated` :4952 |
| 2 backend map | `test_for_url_uses_backend_map` :4346, `test_for_url_force_overrides_map` :4376, `test_for_url_map_unavailable_backend_falls_back` :4391 |
| 3 workload profile | `w281a_speed_profile_routes_to_jsc_engine` :5145, `w281a_speed_profile_without_feature_stays_on_default` :5170, `w281a_profile_beats_stickiness` :5252 |
| 4 sticky / fallback | `test_stickiness` :4145, `test_fallback_recording` :4171, `w127a_record_failure_kind_applies_the_policy` :4867 |
| 5 WASM origin | `test_wasm_heavy_origin` :4106 |
| 6 Node origin | `test_node_api_origin` :4127 |
| 6c code detectors | `test_detect_wasm_in_code` :4190, `w251a_code_detection_selects_backend_when_enabled` :4970 |
| 6d heavy-JS hints | `w728a_heavy_hints_route_to_jsc_when_available` :5407, `w728a_hints_bypass_ordinary_stickiness` :5491 |
| 7 extraction default | `w408a_extraction_mode_defaults_to_quickjs_and_keeps_overrides` (`crates/jsrt/tests/w408a_selector_extraction.rs`) |
| availability gate | `w251a_hint_without_backend_feature_stays_on_default` :4930 |

Check it with `tools/measure/c17-branch-coverage.sh` (greps every row above and
fails if one is missing).
