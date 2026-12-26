# testkit — release verification harness

`testkit` hosts the release gates (`kyvelix-gate-runner`), the soak driver
(`kyvelix-soak`), the scrape/TTE benchmark (`kyvelix-scrape`), the WPT
runner and the replay harness.

## One-command release verification (W753A)

`kyvelix-gate-runner verify` reproduces the published release claims from
**prebuilt bins only** — no workspace source, no `cargo`, no Node, no test
corpus. The engine is driven entirely over CDP.

```sh
# full run (default): 7-site matrix × 3 TTE runs, 200 retention cycles, 100 tabs
kyvelix-gate-runner verify --artifact /path/to/release-artifact/

# CI-sized smoke run (4 sites × 1 run, 20 cycles, 10 tabs)
kyvelix-gate-runner verify --profile smoke --artifact /path/to/release-artifact/ --json -

# explicit engine binary (e.g. a pinned refreeze) + JSON report
kyvelix-gate-runner verify --engine-bin /path/to/artifact/kyvelix \
    --json /tmp/verify.json --quiet
```

The artifact directory only needs the `kyvelix` engine bin; when
`source-commit.txt` sits next to it the commit is recorded in the report and
the engine sha256 is always reported (measured with `sha256sum`).

### What it measures

| # | arm | claim |
|---|---|---|
| 1 | **startup** | `spawn → /json/version` (banner and CDP-ready, min/med/max over N runs), gate ≤150 ms |
| 2 | **auto engine selection** | heavy-JS hint (W728A): `quickjs` for `example.com`, `news.ycombinator.com`, `wikipedia.org`; `jsc` for `usa.gov`, `react.dev`, `aliexpress`, `bbc`; plus `--js-backend quickjs` on `react.dev` and `--js-backend jsc` on `example.com` still overriding |
| 3 | **TTE** | time-to-correct-extraction med/p95 per site, block-aware (challenge/captcha/consent pages excluded) |

TTE predicate per site (measured empirically on the refrozen artifact, not
assumed):

| site | engine | marker | predicate |
|---|---|---|---|
| `example.com` | quickjs | `Example Domain` | title-or-text (static; locale-proof) |
| `news.ycombinator.com` | quickjs | `Hacker News` | title-or-text |
| `wikipedia.org` | quickjs | `Wikipedia` | title-or-text |
| `usa.gov` | jsc | `USAGov` | text-only (hydration must render it) |
| `react.dev` | jsc | `The library for web and native user interfaces` | text-only |
| `aliexpress` | jsc | `AliExpress` | text-only |
| `bbc` | jsc | `BBC` | text-only (hydration never runs ⇒ censored, see W714A) |

Static pages count the `<title>` because the delivered document *is* the
extraction result; JS-heavy pages require rendered body text so a parse-time
`<title>` cannot fake a fast TTE.
| 4 | **sequential retention** | N `createTarget → Page.navigate → Kyvelix.ready → Kyvelix.extract → closeTarget` cycles in ONE process: per-100-cycle RSS deltas, tail-50 least-squares slope, plateau / bounded / slope verdict |
| 5 | **100-tab soak** | marginal MB per tab (sum of per-tab RSS deltas ÷ tabs) against the 2048 MB budget |
| 6 | **fingerprint gate** (W763A) | engine-only canvas/WebGL/realm/leak contract across `quickjs`×`jsc` × personas — see [Regression gates](#regression-gates-w763a-fingerprint--frame-realms) |
| 7 | **frame-realm perf gate** (W763A) | 20-iframe install cost (≤9000 ms total, ≤400 ms per realm) and a plain control page — the W759A regression |

Everything is sequential in one process per arm on the CDP port
`--port` (default **10780**; the harness refuses a busy port rather than
reuse another process). Every arm sets
`KYVELIX_EXTRACTION_MODE=1 KYVELIX_NAV_DEADLINE_MS=20000`, i.e. the published
scraping configuration, regardless of the reviewer's shell — **except** arms 6
and 7, which unset extraction mode because they measure the full render/realm
surface (see the W763A section).

### Engine identity

Per-run engine identity is the **stack-format probe**
(`null.x` caught, `String(e.stack)` classified: `    at …` = QuickJS,
`fn@url` = JSC). When the probe cannot answer, the identity falls back to the
selector decision parsed out of the engine log (`[backend] … backend=jsc`
with `KYVELIX_BACKEND_DEBUG=1`, and the `[W728A] heavy-js hint … backend=jsc`
line). The report records `detected`, `decision` and `identity_source`
(`stack-probe` / `selector-log` / `none`) so a mismatch is diagnosable.

### Counters: `readyTimeouts` semantics (W740A fix)

W740A reported `readyTimeouts = <cycle count>` for every healthy run because
it counted `Kyvelix.ready` replies with `ready:false`. That reply is
**documented behaviour** — for a script-bearing page the native readiness
probe answers `ready:false` immediately and the call serves as the nav-idle
barrier; hydration continues.

The verify report (and the JSON) therefore separates:

| field | meaning |
|---|---|
| `ready_polls` | `Kyvelix.ready` round trips attempted (≈ one per cycle) |
| `ready_timeout` | the barrier never answered inside its budget — a **true failure** |
| `nav_failures` | `Page.navigate` returned `errorText` / failed |
| `extract_failures` | `Kyvelix.extract` failed / answered `ok:false` |
| `extract_empty` | extraction answered but the text was empty (reported, **not** a failure) |
| `create_failures` / `close_failures` | target lifecycle failures |

TTE medians and p95 **exclude timed-out runs explicitly**
(`n_excluded_timeout`), blocked runs (`n_excluded_blocked`) and navigations
that failed (`n_excluded_nav`). A site whose every run timed out is reported
`censored: true` with `med_ms: null` — never a fabricated number.

### Output

A compact table goes to stdout and one JSON object is written
(`--json PATH`; `--json -` prints JSON instead of the table; default
`kyvelix-verify.json` in the cwd). Exit codes: **0** every arm passed,
**1** a claim failed, **2** setup error (bad args, missing engine, busy port).

JSON top-level keys: `wave`, `profile`, `port`, `engine` (path/size/sha256/
source_commit), `startup`, `engine_selection` (`auto`, `overrides`),
`fingerprint` (W763A arms + checks, null when `--no-fp-gate`),
`frame_realms` (W763A arm timings + checks, null when `--no-frame-gate`),
`tte` (`runs`, `sites`, `overall`, `exclusion_policy`), `retention`
(`rss_kb`, `per_100_delta_mb`, slopes, `verdict`, `counters`), `soak`,
`checks`, `failures`, `pass`.

### Example run (refrozen artifact `7838e8d4`, bins only)

Command actually run for W753A (gate-runner from the W753A CI build
`f4031e52`, engine = the refrozen `7838e8d4` bins, host load 0.44):

```sh
kyvelix-gate-runner verify \
  --artifact /mnt/sharedata/kybro-ci-artifacts/7838e8d4ca8b9b5eaaba2a658d13254eeed1aeb9/ \
  --port 10780 --json /tmp/w753a-verify.json
```

```
engine   : …/7838e8d4…/kyvelix (25,017,960 B, sha256 82e4cfb7e6c3…)
commit   : 7838e8d4ca8b9b5eaaba2a658d13254eeed1aeb9
[1] STARTUP            banner med 3.86 ms · CDP-ready med 4.26 ms (≤150)      PASS
[2] ENGINE SELECTION   7/7 matrix (quickjs example/hn/wiki, jsc usa/react/ali/bbc,
                       identity = stack-probe on all 7) · overrides 2/2        PASS
[3] TTE med/p95 ms     example 26.8/47.7 · hn 313.4/588.2 · wiki 1240.9/1475.9
                       usa 5755.2/7817.0 · react 2856.6/3050.9 ·
                       aliexpress 15906.0/16972.4 · bbc CENSORED (3/3 timeout)
                       overall 18 includable runs, med 2115.1                   PASS
[4] RETENTION quickjs  10.8 → 39.6 MB (HWM 45.6) · per-100 Δ +33.1, +0.1 MB
                       tail-50 0.026 MB/cyc · PLATEAU · ready_polls 200,
                       ready_timeout 0, nav_failures 0, extract_empty 0        PASS
[5] SOAK quickjs       100 tabs · high-water 639.2 MB / 2048 · marginal 628.5 MB
                       · 6435 kB/tab · nav failures 0                          PASS
VERDICT: PASS
```

Notes: the first per-100 retention delta carries the process warm-up (baseline
is sampled at 0 tabs); the plateau claim is the tail-50 slope. `bbc` is
censored by design — its visible text is empty until hydration, which never
runs (W714A); `Kyvelix.extract.json` is the supported path there. Full JSON:
`w753a-verify.json` in the W753A worktrack directory.

### Regression gates (W763A): fingerprint + frame realms

Two regressions reached a pin because no gate looked at them, so `verify` now
runs two more gates. Both are **engine-only** (no Chrome, no Node, no corpus):
the fixture pages are embedded in the gate-runner binary and served from an
in-process `127.0.0.1` socket by `testkit::verify_probe`.

```sh
# both gates, full profile (3 personas × 2 backends, 20 iframes × 3 reps)
kyvelix-gate-runner verify --artifact /path/to/release-artifact/

# CI-sized: 2 personas × 2 backends, 10 iframes × 2 reps, no cache-off arm
kyvelix-gate-runner verify --profile smoke --artifact /path/to/release-artifact/

# only the regression gates' evidence (skip the network/soak arms is not a flag;
# tune the gates directly instead)
kyvelix-gate-runner verify --fp-personas chrome131-win11,chrome131-linux \
    --fp-engines quickjs,jsc --frame-iframes 20 --frame-reps 3 \
    --artifact /path/to/release-artifact/
```

**[2] fingerprint gate** (`testkit::verify_fp`) — per `(engine, persona)` arm the
engine is spawned, the probe page loaded in **two independent targets** (two
"worlds"), and these checks run:

| check | assertion (the regression it pins) |
|---|---|
| `arms` / `webgl-present` | every arm produced a payload and a WebGL context |
| `canvas-step-stability` | canvas hash identical after `getContext` → `getParameter(VERSION)` → `getSupportedExtensions` → `getExtension` → `MAX_TEXTURE_SIZE` → viewport/clear → `drawArrays` (**W752A**: the flip fired on the first `getParameter`) |
| `canvas-iframe-parity` | top realm hash == same-origin child realm hash |
| `canvas-world2` | the canonical fingerprint is byte-identical in world 2 |
| `engine-parity` | QJS == JSC: canvas hash + WebGL identity tuple per persona |
| `persona-distinct` | canvas hash **and** WebGL identity differ across personas (**W752A**: persona-blind `662048736`) |
| `persona-stable` | identical within a persona across worlds and backends |
| `globals-no-leak` | zero `__ky*` names via `Object.keys(window)`, `getOwnPropertyNames(window)` and `in` (**W752A #1**) |
| `document-all` | `typeof document.all === 'undefined'`, falsy, `== null` |
| `performance-tostring` | `[object Performance]` |
| `time-origin` | `abs(Date.now() - (timeOrigin + now)) < 1000 ms` (**W752A #4**) |
| `worker-roundtrip` | a dedicated worker replies inside 5 s (**W752A #6**) |
| `computed-style-margin` | `getComputedStyle(document.body).marginTop == '8px'` |

**[3] frame-realm perf gate** (`testkit::verify_frame`) — a 20-iframe fixture
appends `about:blank` iframes from one timer callback (the W759A measurement
shape) and a plain control page with no iframes. Per repetition the gate records
the engine-side `performance.now()` total, the **per-realm** cost (total ÷
iframes), the per-iframe append-delta median and the driver-side evaluate wall
time. Budgets, quoted at 20 iframes and scaled linearly (`--frame-iframes 10`
halves the total budget). **The total is derived from the per-realm budget and
floored at it (WKA79):** `effective total = max(requested, per_realm × frames)`,
so a total check can never be stricter than the per-realm check it is paired
with — the WKA78 defect was a tight total (4500) *below* `250 × 20 = 5000`, which
failed a healthy quiet host 5 times in 6.

**The default profile is the gate; the tight profile is a diagnostic (WKA90).**
`--frame-per-realm-ms 400` (the default) gates. `--frame-per-realm-ms 250` (the
tight variant, `--frame-budget-ms 5000`) is a **stress/diagnostic** profile: its
two budget checks are printed and recorded but **never fail the run** — the
output literally says `tight: diagnostic, not a gate`. This was forced by
evidence: 250 ms sits *inside* the shared-host load-noise band a healthy pin
shows — 228 ms on a quiet window (WKA78) but **267–398 ms/realm at load 6–9**
(WKA85, WKA90), and the pre-fix artifact fails identically, so the number, not
the pin, was the problem. Any "tight" value with real headroom at load ≤8
(≈440 ms) would be *looser* than the default 400, so raising it is meaningless.
The WKA79 structural rule still holds for **both** profiles, and the default gate
still fails WKA58's 1081–1383 ms/realm regression by 2.7–3.5×.

| check | budget | W759A evidence |
|---|---|---|
| `frames-budget` | 20-iframe total ≤ **9000 ms** = 400 × 20 + 1000 (median of 3; **+12.5 %** over the 8000 ms per-realm floor). Diagnostic tight: `--frame-budget-ms 5000` = 250 × 20, reported not gated | 3837–4628 ms before `eb47e688`, **13222–13871 ms** after; W763A demo: 4899–6028 ms healthy vs **15114–17882 ms** regressed |
| `per-realm-budget` | ≤ **400 ms** per frame realm (the gate). Diagnostic tight: `--frame-per-realm-ms 250`, reported not gated | ≈202 ms before, **≈690 ms** after; W763A demo: 222–256 ms healthy vs **856–881 ms** regressed |
| `plain-page` | nav → ready ≤ **2000 ms** (gates in every profile) | proves the whole engine is not slow |
| `arm-completed` | every repetition produced the requested frame count (gates in every profile) | — |

In the diagnostic profile `frames-budget` / `per-realm-budget` render as `DIAG`
(not `PASS`/`FAIL`) and their detail carries the measured number plus
`OVER`/`within` and `NOT gated`; the JSON records `diagnostic: true` and
`profile: "diagnostic"`. `arm-completed` and `plain-page` still gate in *every*
profile, so a crashed/empty arm or an engine-wide slowdown is never hidden.

The full profile also measures a `KYVELIX_PRELUDE_CACHE=0` arm as **evidence**
(it separates "cached install path" from "page JS": W759A saw 4184–4513 ms with
the cache off on the slow pin). It is printed and recorded, never gated.

Both gates respect the reviewer's environment: they unset
`KYVELIX_EXTRACTION_MODE` / `KYVELIX_EXTRACTION_JSC` / `KYVELIX_NAV_DEADLINE_MS` /
`KYVELIX_PRELUDE_CACHE` so a shell that publishes the scraping configuration
cannot silently change what is measured. Disable either gate with
`--no-fp-gate` / `--no-frame-gate`; every check is also a row in `[8] CHECKS`
and in the JSON (`fingerprint`, `frame_realms`), and any failing check makes
`verify` exit 1.

### CI usage

`verify --profile smoke` is the CI-sized variant (no live heavy-site medians
beyond one run). The full profile is the reviewer command. Neither needs the
workspace: ship the release artifact directory and the
`kyvelix-gate-runner` bin from the same build.

## W434 extraction-resource policy gate (WKA15)

`kyvelix-gate-runner w434` (alias `policy`) re-derives the W434/W442A
"0 violations" claim **from a release artifact**. It previously lived only in
the `kyvelix-w434` testkit binary, which is not one of the six shipped bins, so
every published claim needed a source build.

```sh
kyvelix-gate-runner w434 --artifact /path/to/release-artifact/ --json -
```

No corpus, no Node, no workspace: the fixture pages (a clean inline-only page
and an external CSS + 4 images + font + video page) are embedded in the
gate-runner binary and served from an in-process `127.0.0.1` socket. Each arm
spawns the shipped engine on `--port` (default 10775, arms use +1, +2, …) and
the server logs every request by type with arrival times; the verdict is
[`testkit::w434`](src/w434.rs)'s `check_policy` over that log.

| arm | page | engine config | gate |
|---|---|---|---|
| `clean/extraction` | inline CSS + `data:` image/font | `KYVELIX_EXTRACTION_MODE=1` | **strict**: 0 visual requests |
| `visual/extraction` | external CSS/img/font/video | `KYVELIX_EXTRACTION_MODE=1` (published config) | 0 image/media/font (a stylesheet for the CSS visibility walk is the sanctioned lazy escalation) |
| `visual/extraction+block` | same | `… + KYVELIX_BLOCK_VISUAL_RESOURCES=1` (W442A F1/F2) | **strict**: 0 stylesheet/image/font/media |
| `visual/render` | same | full render | **negative control**: the server must observe `Image` + `Stylesheet`, or the run fails |

The negative control is the point: a gate that only ever prints `0` cannot
prove it is measuring the engine. On a healthy pin the render arm fetches
`Stylesheet`, `Image` and `Media` (it never fetches `Font` — the Font Loading
API is a readme.md §17 P0 gap, so the negative control requires
`Image`+`Stylesheet` and *reports* the other classes), trips the strict policy,
while both extraction arms stay at zero. The published extraction config in
this run fetched **no** external stylesheet either (0/0/0/0), so the strict and
relaxed rules agree on this pin — the output always shows both, including the
one-stylesheet case when a page's visibility walk does pull the sheet.

Output: one row per arm with per-type counts (Document/Script/Stylesheet/
Image/Font/Media), `VIOLATION …` lines, `policy violations = N |
W434A_POLICY_DONE`, and a `W434A_GATE_PASS|FAIL` verdict. JSON records engine
path/size/sha256/commit, per-arm `types`, `detected`, `violations_strict` and
`violations`. Exit codes: **0** every gated arm passed, **1** a gate failed
(a failed arm or an unproven negative control), **2** setup error (bad args,
missing engine, busy port).

### Example run (WKA15 CI build `23b9c7a3`, engine sha256 `f49267d1…`)

```sh
kyvelix-gate-runner w434 \
  --artifact /mnt/sharedata/kybro-ci-artifacts/23b9c7a39c8e4336cf28eb501a0517621f72894e/
```

```
engine   : …/23b9c7a3…/kyvelix (25,564,360 B, sha256 f49267d160517145…)
commit   : 23b9c7a39c8e4336cf28eb501a0517621f72894e
backend  : quickjs
| arm | mode | ready ms | Document | Script | Stylesheet | Image | Font | Media | violations | verdict |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| clean/extraction | extraction | 10 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | PASS |
| visual/extraction | extraction | 13 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | PASS |
| visual/extraction+block | extraction+block | 11 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | PASS |
| visual/render | render | 35 | 1 | 0 | 1 | 4 | 0 | 1 | 0 | PASS |
  visual/render: detected ["Image", "Stylesheet", "Media"]
  note visual/render: 3 strict-policy difference(s), permitted by the arm rule …
[w434] policy violations = 0 | W434A_POLICY_DONE
[w434] arms 4 · negative control on | W434A_GATE_PASS
```

The render row is the detection proof: 4 images, 1 stylesheet and 1 media
request observed and flagged by the strict policy, while the two extraction
arms are 0/0/0/0. A broken configuration fails loudly: `--js-backend
no-such-backend` makes every arm fail to spawn and the gate exits **1** with the
per-arm `arm failed:` violations in the JSON — it never prints a silent `0`.

## Hydration gate + API-surface gate (WKA18)

`kyvelix-gate-runner hydration` (alias `wka18`) answers a failure class **no
existing gate could see**: a page whose own JS throws on a missing DOM/BOM API
and whose error boundary then replaces the document. On 2026-12-24 two major
sites silently extracted **0–70 chars** this way (react.dev, nextjs.org) while
the fingerprint and frame gates both passed — they measure surfaces that keep
working while hydration is dead.

```sh
# both gates, all four arms (extraction + render) × (native + prelude DOM model)
kyvelix-gate-runner hydration --artifact /path/to/release-artifact/

# one gate, fast: API surface only, shipped extraction config
kyvelix-gate-runner wka18 --only api --modes extraction --json -
```

No corpus, no Node, no workspace: the fixtures and the probe page are embedded
in the gate-runner binary and served from an in-process `127.0.0.1` socket; the
shipped engine is driven over CDP. Every arm sets
`KYVELIX_NATIVE_DOM=1|0` explicitly, because the bug is a **two-model**
divergence: WKA11 measured `ChildNode.after` present on the prelude JS DOM but
missing on the native Rust-arena model.

### Gate 1 — hydration

Two fixtures shaped like the real failures (React-19-shaped and
Next-App-Router-shaped). Each performs the commit a real framework does —
comment-marker insertion through `after`/`before`/`replaceWith`, a
`visualViewport` layout-effect subscription, class/style commit work,
font-ready/microtask checks — and, **exactly like React 19 / Next**, replaces
the document on any throw (`<html id="__error__">` /
`<html id="__next_error__">`) and records `window.__fixtureResult`.

| check | assertion |
|---|---|
| `page-complete` | the fixture document parsed to its end. `render` arms require `document.readyState === 'complete'`; `extraction` arms also accept the fixture's own post-parse sentinel, because extraction mode suppresses the load tail (the WKA15 contract) |
| `hydration-ok` | `window.__fixtureResult === 'HYDRATED_OK'` (`ERROR_BOUNDARY` / `NEXT_ERROR_BOUNDARY` is the framework's own verdict) |
| `extracted-text` | the **engine's** `Kyvelix.extract` text is at least the fixture's server-rendered visible text (non-whitespace chars, so block joining cannot skew it: 66 for React-19, 41 for Next). The React-19 error page is 54 chars — this is the "silently 0–70 chars" guard |
| `root-intact` | `<html>` was not re-tagged `__error__`/`__next_error__` **and** the root element still carries `data-wka18="react19|nextjs"`. Both boundary paths set the id and replace the body, so the marker cannot survive. This is what catches the Next boundary (its 70-char error page is above the 41 threshold). The body-text heuristic is **not** gated: the native model's `body.textContent` includes `<script>` source (WKA18 demo: 3333 chars for a 78-char page), which is a separate fidelity finding |
| `no-missing-api-error` | no uncaught page error (window `error` / `unhandledrejection`, or a recorded hydration-step throw) mentions a missing API — `is not a function`, `is not defined`, `Cannot read propert`, `is not a constructor`, … |

Arms: `{extraction, render}` × `{native, prelude}` × `{react19, nextjs}` = 8
fixture runs × 5 checks = **40 gated checks**, plus the API gate's 2 arms +
1 coverage check = **43 checks** for a full run.

### Gate 2 — API surface

A trimmed WKA11 probe: a **curated** table (`API_NAMES` in
`src/hydration_gate.rs`) of names Chrome 131 has and that actually broke sites,
evaluated on **both** DOM models in one `Runtime.evaluate`:

* `Element`/`Text`/`Comment` `after` / `before` / `replaceWith` (React 19
  hydration commit, Next flight rows);
* `visualViewport.addEventListener` / `removeEventListener` / `dispatchEvent`
  (react-dom `ViewportMetrics`, Next top-window listener);
* `ResizeObserver.observe` / `unobserve` / `disconnect` (React 19 dev overlay,
  Next router);
* `document.fonts.add` / `load` / `check` / `forEach` / `[Symbol.iterator]` /
  `size` (font-ready paths);
* EventTarget on `performance`, `screen` and `document.fonts`
  (`addEventListener` / `removeEventListener` / `dispatchEvent`).

The probe expression is generated from the Rust table, so probe and expectation
cannot drift (a unit test asserts every id appears), and it records the
**`typeof`** of each value — a function *source* string can never satisfy a
`function` expectation.

One check per arm (`api-surface`: no curated name is missing) plus one
gate-level check (`both-models-covered`). The model is deliberately not a
per-arm gate: model selection is a per-page engine heuristic
(`KYVELIX_NATIVE_DOM` merely permits/forbids the native arena), so forcing it on
one page does not prove the model. The API arms therefore run in the shipped
**extraction** config — the only config where the native arena exists — one arm
per `KYVELIX_NATIVE_DOM=1|0`, the observed model is recorded (classified with
the WKA11 marker keys + the element constructor), and the gate fails unless
**both** models were observed. A model that cannot be obtained is a named FAIL,
never a silent skip.

The Chrome-absent set (`document.createEventObject`, `window.attachEvent`,
`window.event`) is **reported as evidence, never gated**, so a "fix" cannot
quietly add non-Chrome surface.

Output: a per-check tube table (`PASS`/`FAIL` per check per arm), `FAIL …`
lines carrying the observed value, `checks N failed M |
WKA18_HYDRATION_DONE` and a `WKA18_GATE_PASS|FAIL` verdict. JSON records engine
path/size/sha256/commit, every fixture's diagnostics (`ready_state`,
`fixture_result`, `html_id`, `root_marker`, `body_len`, `extract_len`,
`page_errors`, the step log) and every API name's `typeof`. Exit codes: **0**
every gated check passed, **1** a check failed, **2** setup error (bad args,
missing engine, busy port).

**Do not weaken a FAIL.** If the gate fails on the current artifact the fix is
in the engine (`cdp` prelude / `native_dom`), not in the gate: WKA11's causal
A/B proved the ChildNode + `visualViewport` pair is exhaustive for the
Next-shaped fixture.

### Example run (WKA18 demo)

Gate-runner from CI build `a304d433`, engine = newest verified artifact
`bffff82a` (sha256 `4eb8042a…`, 25,566,280 B), host load ≈2:

```sh
kyvelix-gate-runner hydration \
  --engine-bin …/bffff82a…/kyvelix --port 10790 --timeout-ms 8000
```

```
## [1] HYDRATION
| arm | model | fixture | page-complete | hydration-ok | extracted-text | root-intact | no-missing-api | verdict |
|---|---|---|---|---|---|---|---|---|
| extraction | native  | react19 | PASS | PASS | PASS | PASS | PASS | PASS |
| extraction | native  | nextjs  | PASS | PASS | PASS | PASS | PASS | PASS |
| extraction | prelude | react19 | PASS | FAIL | FAIL | FAIL | PASS | FAIL |
| extraction | prelude | nextjs  | PASS | FAIL | PASS | FAIL | PASS | FAIL |
| render     | native  | react19 | PASS | PASS | PASS | PASS | PASS | PASS |
| render     | native  | nextjs  | PASS | PASS | PASS | PASS | PASS | PASS |
| render     | prelude | react19 | PASS | FAIL | FAIL | FAIL | FAIL | FAIL |
| render     | prelude | nextjs  | PASS | FAIL | PASS | FAIL | FAIL | FAIL |
  FAIL extraction/prelude/react19: hydration-ok — __fixtureResult=ERROR_BOUNDARY
       first throw step visualViewport.addEventListener: TypeError: not a function
  FAIL extraction/prelude/react19: extracted-text — Kyvelix.extract 54 chars (threshold 66, body 64)

## [2] API SURFACE
| arm | model expected | model observed | ctor | names | missing | verdict |
|---|---|---|---|---:|---:|---|
| extraction | native  | native  | HTMLElement    | 20/28 | 8 | FAIL |
| extraction | prelude | prelude | HTMLDivElement | 20/28 | 8 | FAIL
  FAIL api/extraction/native: 8 of 28 missing: document.fonts.add/load/check/forEach/
       iterator/size=undefined, screen.addEventListener/removeEventListener=undefined
  FAIL api/extraction/prelude: 8 of 28 missing: visualViewport.addEventListener/
       removeEventListener/dispatchEvent=undefined, ResizeObserver.observe/unobserve/
       disconnect=undefined, screen.addEventListener/removeEventListener=undefined

api models observed: native, prelude (both required)
checks 43 · failed 14 · must-be-absent leaks 0 (evidence, not gated)
WKA18_GATE_FAIL
```

The verdict is **FAIL, as evidence, not a gate defect**: the same gate reports
20/20 hydration checks PASS on the native model (so it can pass) and 20/28 API
names present on both models (so the probe measures). What it pins on this pin:

* the **prelude** DOM model still throws `visualViewport.addEventListener is not
  a function` during hydration and its error boundary replaces the document —
  the exact "silently 0–70 chars" failure (WKA11 P0 #1 still open on
  `bffff82a`; the ChildNode fix *is* present, native model hydrates);
* `ResizeObserver.observe/unobserve/disconnect` missing on prelude;
* `document.fonts.*` (Font Loading API) missing on native;
* EventTarget on `screen` missing on both models;
* `document.createEventObject` / `window.attachEvent` / `window.event` correctly
  absent on both (0 must-be-absent leaks).

## `kyvelix scrape` durability gate (WKA88)

`kyvelix-gate-runner durability` (alias `wka88`) turns the WKA54 durability
measurement into a **repeatable gate that runs from a release artifact**. WKA54
("1,000 URLs at concurrency 4 and 8: 875 ok / 125 blocked / 0 errors, flat
per-engine RSS, no fd/thread growth, no orphaned child, no text drift") was a
hand-rolled run on one artifact; nothing could re-derive it. This subcommand
re-derives it in ~5–20 minutes with a printed per-check table.

```sh
# fast arm: 200 URLs, concurrency 4
kyvelix-gate-runner durability --artifact /path/to/release-artifact/

# full WKA54 arm: 1,000 URLs (~5,300 s auto wall budget)
kyvelix-gate-runner durability --artifact ART/ --urls 1000 --concurrency 4 \
  --js-backend quickjs --json /tmp/wka88.json

# plus the reset-vs-persist session comparison (WKA54 §6)
kyvelix-gate-runner durability --artifact ART/ --session-arm --session-urls 200
```

No corpus, no Node, no workspace, **no cargo**: the eight WKA54 page shapes are
embedded in the gate-runner binary and served by an in-process loopback server
on `127.0.0.1…127.0.0.8`, and every URL is scraped by the shipped engine's own
`kyvelix scrape` subcommand (`--engine ART/kyvelix`, so the child engines are the
artifact too).

| shape | served | gate expectation |
|---|---|---|
| `static` | 200, >1 KB visible text, `Set-Cookie c<id>` | 200, unblocked, `payload_text=false`, ≥600 chars |
| `ssr` | 200, `__NEXT_DATA__` hydration JSON only | 200, unblocked, `payload_text=true` |
| `jsonld` | 200, JSON-LD `Article` only | 200, unblocked, `payload_text=true` |
| `iframe` | 200, same-origin `<iframe src="/static/frame-<id>">` | 200, merged text ≥600 chars |
| `bigscript` | 200, ~300 KB inline script writes the text | 200, 30…2,000 chars (the script source must not leak) |
| `blocked403` | **403** refusal body (no vendor phrase) | blocked, class exactly `http-status-403` |
| `slow` | 200 after a **400 ms** TTFB | 200, unblocked |
| `redirect` | 302 → 302 → 200 `/static/redirect-final-<id>` | 200, `final_url` ends on the final route |

The URL plan is **id-major** (every eight consecutive URLs cover all eight
shapes), so the light/heavy sawtooth WKA54 had to explain away cannot bias the
slope fit. `--urls 200` = the 200 unique URLs once; `--urls 1000` = each URL
five times (which is what makes the within-run text-sha check meaningful).

### What it asserts

| check | rule |
|---|---|
| exit code | `3` when the corpus contains a blocked shape, `0` otherwise |
| errors | `summary.errors == 0` |
| ok / blocked / `summary.urls` | exactly the planned counts |
| `by_status` | exactly the planned histogram (`{200:175, 403:25}` on the 200 arm) |
| `by_block_class` | exactly `{"http-status-403": 25}` |
| shape / text × 8 | status + blocked + `payload_text` + final URL, and the text band |
| **rss plateau** | **load-aware**, three signals: fails only when the second-half mean is **> 1.5×** the first half **and** the per-engine slope is **> 20 MB/100 URLs** **and** the tail slope (last quarter) is **> 10 MB/100**. Any one of the three is host/page noise — the 300 KB script page alone moves per-engine RSS 18 → 42 MB (measured on `5efca999`), so a slope fitted on a short arm can look superlinear on a flat loop |
| rss slope/engine, tail slope, raw tree slope | `INFO` rows — the numbers are printed, they never decide the run |
| peak tree rss | ≤ **3,072 MB** — a **runaway guard** (the harness runs under a 4 GB scope), not the plateau test: absolute RSS on a shared host is not a verdict |
| fd growth | slope ≤ **5/100 URLs** unless the halves ratio is **> 1.5×** (a real per-URL fd leak adds ≥100 over a 200-URL arm and doubles the halves; four-sample oscillation does neither) |
| thread growth | slope ≤ **10/100 URLs** unless the halves ratio is **> 1.5×** (same reasoning) |
| engine children | tree never exceeds `concurrency + 2` processes |
| corpus used | ≥ 8 distinct paths served |
| orphan children | 0 processes left holding a CDP port from this run's exclusive window |
| text sha (run) | repeated URLs in one run → one sha256 + one length |
| text sha (repeat) | a second pass over `--stable-repeat` URLs reproduces the sha256 |
| wall budget | `--wall-budget-s` (default `5 s/URL + 300 s`, min 900) |
| session arm | optional `--session-arm`: the `--reset-session` and persistent `--session-dir` paths each scrape `--session-urls` static URLs → 0 errors on both, peak-RSS ratio ≤ 2×, and ≥ 90 % of the `Set-Cookie` ids persisted in the persistent arm (WKA54 §6 measured 199/200). It compares the two flag paths; it does not chunk-reset, which was WKA54's hand-rolled arm |

The plateau is measured **per engine** (`tree RSS ÷ live engines`) so a
scheduler change in how many engines are alive cannot move the verdict, and it
is measured on **halves** so the page-shape mix averages out. `--urls 200` gives
eight samples (one per 25 URLs); the 1,000-URL arm gives twenty.

Rows marked `INFO` are evidence, not gates. Every failure — including an
internal panic — is printed as a row of this table plus a non-zero exit
(`1` check failure, `2` setup error), so a red run names the check instead of
producing a backtrace.

Two measurement details are deliberate:

* the slope rows use **per-engine** RSS (`tree RSS ÷ live procs`). Raw tree RSS
  tracks how many engines happen to be alive at the sampling instant — a
  scheduler fact, not retention — so gating on it would be a sawtooth test. The
  raw slope is still **printed** next to it.
* the `urls_done == 0` sample (taken right after the spawn, before any child
  exists) and a duplicated closing sample are excluded from the fits: the first
  would bias the slope negative and could mask a real leak.

### Process, port and cleanup discipline

* fixture port: first free pair in **9480–9499**; `port + 1` is reserved (both
  probed with `port_guard::probe_listenable`, i.e. `SO_REUSEADDR` exactly like
  the engine, so a `TIME_WAIT` residue cannot trip it and a *live* holder is
  reported with its `/proc` cmdline).
* engine CDP window: **11920–11939** (`--port-base` + `concurrency` slots + 2),
  every port probed free before the run.
* `kyvelix scrape` is spawned as its own process-group leader and reaped by
  **exact PGID** (`port_guard::spawn_engine_in_group` / `reap_engine`); the
  per-URL child engines are reaped by the scrape parent and the gate then
  *proves* it by scanning `/proc` for any `--remote-debugging-port` inside this
  run's exclusive window.
* the wall budget kills the process group and turns the `wall budget` row (and
  `exit code`) into FAIL instead of hanging the harness.
* everything written lands under `--work-dir` (default `/tmp/opencode/wka88`)
  and is deleted on exit unless `--keep-work`.

### Example run (CI artifact `f9c08f3c`, engine sha256 `74084905…`, 27,473,032 B)

```sh
kyvelix-gate-runner durability --artifact /mnt/sharedata/kybro-ci-artifacts/f9c08f3c…/ \
  --urls 200 --concurrency 4 --session-arm --session-urls 40
```

```
corpus   : 8 hosts on 127.0.0.1-8:9480 · 200 URLs · conc 4 · 307 requests / 276 distinct paths
| by_status | exact histogram | {200:175, 403:25} vs planned {200:175, 403:25} | PASS |
| by_block_class | exact histogram | {http-status-403:25} vs planned {http-status-403:25} | PASS |
| shape redirect | 25/25 classified | 25/25 | PASS |
| text redirect | >= 600 chars | 1057..=1064 (25 in band/25) | PASS |
| rss plateau | halves <= 1.5x unless slope > +20 AND tail > +10 MB/100 | halves 1.17x · slope -1.57 · tail -132.57 MB/100 | PASS |
| peak tree rss | <= 3072 MB (runaway guard, not the plateau test) | 202.2 MB (PSS 114.2) | PASS |
| fd growth | slope <= +5/100 unless halves > 1.5x | -6.10/100 · halves 0.78x · 20 -> 0 (max 29) | PASS |
| thread growth | slope <= +10/100 unless halves > 1.5x | -9.71/100 · halves 0.85x · 48 -> 1 (max 49) | PASS |
| engine children | <= 6 procs | 5 max procs seen | PASS |
| orphan children | 0 | 0 | PASS |
| text sha (run) | 0 drift | 0 | PASS |
| text sha (repeat) | 0 drift | 0 over 8 URLs | PASS |
| session cookies | >= 36 persisted | 40 (reset arm 40) | PASS |

arm      : 200 URLs, conc 4, exit 3, 67.5 s
summary  : ok=175 blocked=25 errors=0 retries=0 p50=4.4 ms p95=403.8 ms text_bytes=105,870
[wka88] checks 38 · failed 0 · WKA88_GATE_PASS
```

The full WKA54 arm on the same artifact (`--urls 1000 --concurrency 4`, 413.7 s):

```
| ok | 875 | 875 | PASS |
| blocked | 125 | 125 | PASS |
| by_status | exact histogram | {200:875, 403:125} vs planned {200:875, 403:125} | PASS |
| by_block_class | exact histogram | {http-status-403:125} vs planned {http-status-403:125} | PASS |
| rss plateau | halves <= 1.5x unless slope > +20 AND tail > +10 MB/100 | halves 1.04x · slope +0.09 · tail -3.47 MB/100 | PASS |
| peak tree rss | <= 3072 MB (runaway guard, not the plateau test) | 192.5 MB (PSS 107.7) | PASS |
| fd growth | -0.45/100 · halves 0.91x · 20 -> 9 | PASS |
| thread growth | -1.10/100 · halves 0.90x · 35 -> 11 | PASS |
| orphan children | 0 | 0 | PASS |
| text sha (run) | 0 drift | 0 | PASS |
| wall budget | <= 5300 s | 413.7 s | PASS |
[wka88] checks 35 · failed 0 · WKA88_GATE_PASS
```

**Per-engine plateau over 1,000 URLs: +0.09 MB/100** (WKA54's hand-rolled number was
+1.0 / +1.3), peak tree RSS 192.5 MB, no fd/thread growth, no orphan, no text drift,
1 transient retry / 0 errors. The same gate also passes against the accepted release
pin 3 (`--engine-bin …/d277d213…/kyvelix`, engine `9565e1c8…`): 35 checks, 0 failed.

## Where the WPT corpus root comes from (WKA105)

Every WPT path is anchored to ONE resolved corpus root. It is never derived from
the process CWD.

| source | when |
|---|---|
| `--wpt-root PATH` | always wins; canonicalised once; a missing path or a non-directory is a **named setup error** |
| runner-binary ascent | no flag: `third_party/wpt` searched up to 12 levels above the `kyvelix-wpt` binary (covers `<ws>/target/<triple>/release/` and the deeper `…/debug/build/testkit/<hash>/out/` test layout) |
| — | otherwise a named setup error telling you to pass `--wpt-root` |

There is deliberately **no compile-time fallback**: embedding `CARGO_MANIFEST_DIR`
would make the shipped binary depend on the builder's checkout path and break
`make repro` (the CI repro job caught exactly that on `kyvelix-wpt` and
`kyvelix-soak` before it was removed).

`--expectations`, `--baseline` and `--results` default to
`<workspace>/tests/wpt/…` where `<workspace>` is derived from the resolved root,
so a run launched from `/tmp` still reads the workspace's own databases instead
of silently creating empty ones beside itself.

**Why this is a gate and not a convenience.** `wpt_server::any_js_wrapper()`
used to read `// META: script=` dependencies through
`format!("third_party/wpt/{}", test)` — a CWD-relative path. With a perfectly
correct absolute `--wpt-root`, a run started anywhere but the workspace root
injected **no** support scripts, so every `*.any.js`/`*.window.js` that needs
`../resources/utils.js` reported `testharness ran zero sub-tests (missing
resources or harness gap)` / `Can't find variable: RESOURCES_DIR` and was scored
as a **failure**. One full run produced **138 fake Pass→fail flips**
(`fetch/api/basic` alone: 19 Pass / 17 Regression instead of 36 Pass / 2 Fail)
with a plausible summary and exit code 0 (WKA92).

Two things now make that impossible:

* **startup preflight** — the runner prints the resolved root, its source, the
  derived workspace and expectations/baseline/results paths, then verifies a
  fixed set of required corpus files (`wpt_paths::PREFLIGHT_REQUIRED`). Missing
  files ⇒ named, non-zero setup error, nothing scored.
* **META-dependency validation** — before the first test runs, every selected
  `*.any.js`/`*.window.js` has its `META: script=` list resolved under the
  corpus root (relative deps against the test's own directory, absolute deps
  against the root, plus the fixture server's built-in routes). An unresolvable
  support script ⇒ named, non-zero setup error. `*.https.*` fixtures are exempt
  and counted (the fixture server speaks no TLS, and their service-worker
  helpers are absent from the sparse corpus). A setup error raised *while*
  serving also aborts the run (`wpt_server::take_setup_errors`).

```sh
# print the whole setup (root, source, paths, counts, META validation) and exit
kyvelix-wpt --print-setup --subset fetch/api/basic

# CWD invariance is a regression test:
#   crates/testkit/tests/wka105_cwd_invariance.rs
```

## WPT per-test timeouts (WKA43)

A WPT test declares its own budget with `<meta name=timeout content=long|short|default>`;
the spec numbers are 60 s / 10 s / 30 s. The runner's **`long` default is 300 s**,
because 60 s is a budget artifact for two fixtures we run:
`dom/nodes/Document-characterSet-normalization-1.html` and `-2.html` create ~105
iframes, each bootstrapping a fresh JS realm, and legitimately need 120-145 s.
WKA34 measured the same file at 43-45 s (Pass) and 168.6 s (Fail) on the same
host; at 60 s the harness killed the page before it published
`__kyvelix_results`, which surfaced as `testharness results not found` and was
scored as a regression or a flake depending on machine load. That is a budget
bug, not semantics.

Precedence (highest first) and how to change it:

| knob | tier |
|---|---|
| `--timeout-long-ms N` | `<meta content=long>` (default **300000**) |
| `--timeout-ms N` | no meta / `content=default` (default 30000) |
| `WPT_TIMEOUT_LONG_MS`, `WPT_TIMEOUT_DEFAULT_MS`, `WPT_TIMEOUT_SHORT_MS` | env equivalents (defaults 300000 / 30000 / 10000) |

```sh
# restore the literal WPT spec budget (60 s long tier)
kyvelix-wpt --timeout-long-ms 60000
WPT_TIMEOUT_LONG_MS=60000 kyvelix-wpt
```

The effective budgets are printed in the run summary
(`per-test budgets: default … | long … | short …`), so a `testharness results
not found` failure can be attributed to the budget rather than the engine.

## Expectations vs baseline — masked regressions (WKA95)

Two files decide a WPT verdict, and they used to disagree silently:

* `tests/wpt/baseline.json` — what the engine is **promised** to do (`Pass`/`Fail`/`KnownFail`).
* `tests/wpt/expectations.json` — the known-fail list, keyed by test path.

An expectation **shadowed** the baseline: when both existed, the expectation won,
so a test whose baseline said `Pass` could observe `Fail`, be reclassified to
`KnownFail`, and never appear in the `Regressions:` count. WKA71 found
`html/dom/historical.html` in exactly that state, and **32 entries** sat on a
baseline-`Pass` promise that way — i.e. a genuine regression could hide behind an
expectation and "0 REG" could still be printed.

The runner now keeps resolving the expectation for the *verdict* (unchanged
behaviour) but reports the shadow separately and every run:

```
║  masked-regressions:   1  (declared   1, undeclared   0)     ║
masked-regressions: 1 (tests whose raw status is worse than baseline.json)
  MASKED-OK html/dom/historical.html — baseline Pass -> observed Fail -> counted KnownFail (expectation KnownFail)
            declared: <reason>
```

* **masked** = a baseline would call the raw result a regression, but an
  expectation exists whose resolution left the counted status a non-`Regression`.
  Unshadowed baseline regressions are not "masked" — they are counted in
  `Regressions:` and fail the run by themselves.
* An undeclared mask **exits non-zero** by default, even when `Regressions: 0`.
* To keep an intentional deviation, the entry must **declare** it:

  ```json
  { "test": "html/dom/historical.html", "expected": "KnownFail",
    "reason": "why this deviation is correct and when it can be re-enabled",
    "masked_ok": true }
  ```

  `masked_ok: true` **without a non-empty `reason` is still a violation** — a
  bare flag is not a justification. A declared mask stays in the masked list
  (visible, never hidden); it only stops failing the run.
* `stale-expectations: N` is an advisory row: entries that reclassified nothing
  (the test already meets the baseline). Delete those so `baseline.json` governs
  — that is how 31 of WKA95's 32 entries were resolved.

Matrix (unit-tested in `wpt.rs`, `wka95_*`):

| baseline | expectation | observed | counted | masked | exit |
|---|---|---|---|---|---|
| Pass | KnownFail | Fail | KnownFail | yes (undeclared) | **1** |
| Pass | KnownFail + `masked_ok` + reason | Fail | KnownFail | yes (declared) | 0 |
| Pass | KnownFail + `masked_ok`, no reason | Fail | KnownFail | yes (undeclared) | **1** |
| Pass | — | Fail | Regression | no | **1** |
| Pass | KnownFail | Pass | Pass | no (stale) | 0 |
| KnownFail | — | Fail | Fail | no (WKA10 status change) | 0 |
| — (no baseline) | KnownFail | Fail | KnownFail | no (nothing promised) | 0 |

WKA95 also added a data-file guard test
(`wka95_shipped_expectations_have_no_undeclared_masks`) that replays every
shipped expectation against the shipped baseline with the worst raw status, so
the DB cannot silently drift back into undeclared masking. The shipped DB
carries **four** declared masks: `html/dom/historical.html` (`document.all`
[[IsHTMLDDA]], W759A) and three `html/dom/render-blocking/*` fixtures whose
first-paint ordering assert inverts by 6–22 ms under load (measured flaky on the
accepted PIN 3 as well, and render-blocking paint gating is out of product
scope), each printed in every run.

## Release checklist — which gates an artifact can actually verify

The release artifact under `/mnt/sharedata/kybro-ci-artifacts/<commit>/` ships
**six** bins: `kyvelix`, `kyvelix-gate-runner`, `kyvelix-replay`,
`kyvelix-scrape`, `kyvelix-soak`, `kyvelix-wpt` (`kyvelix.sha256` covers all
six). Any other testkit binary — `kyvelix-bench-gate`, `kyvelix-test262`, the
`kyvelix-w4xx` diagnostics — is **not shipped** and cannot be used for a
release claim.

| claim / gate | artifact-runnable | how | prerequisites / why not |
|---|---|---|---|
| m3-playwright | ✅ | `kyvelix-gate-runner --only m3-playwright --engine-bin ART/kyvelix` | Node + repo `tests/` scripts; engine is the artifact pin |
| puppeteer / selenium / har | ✅ | `--only puppeteer,selenium,har` | Node + repo `tests/` + fixture server |
| fp-gate (engine contract) | ✅ | `kyvelix-gate-runner verify` (W763A arm) or `--only fp-gate` | engine-only in `verify`; the 49-rule variant shells to `fp_lint` |
| bench-gate | ⚠️ equivalents only | `verify` startup + soak arms | `kyvelix-bench-gate` is **not** in the six bins; CDP-RTT/RSS gate needs a source build (`cargo build -p testkit --bins`) |
| ja4-gate | ❌ source-only | `cargo test -p net --test ja4_live` | it is a Rust test, not a bin |
| **W434 extraction-resource policy** | ✅ **new (WKA15)** | `kyvelix-gate-runner w434 --artifact ART/` | was source-only via the unshipped `kyvelix-w434`; the verdict now lives in the shipped gate-runner |
| **hydration (hydration breaks a page)** | ✅ **new (WKA18)** | `kyvelix-gate-runner hydration --artifact ART/` (alias `wka18`) | embedded fixtures + loopback server; catches the "error boundary replaced the document / 0–70 chars" class the fingerprint and frame gates miss |
| **scrape durability (the WKA54 claim)** | ✅ **new (WKA88)** | `kyvelix-gate-runner durability --artifact ART/` (alias `wka88`); `--urls 1000` for the full arm | embedded 8-shape loopback corpus; drives the artifact's own `kyvelix scrape` — needs nothing but the artifact bin, exits non-zero with a per-check table |
| **API surface (Chrome-131 DOM/BOM names)** | ✅ **new (WKA18)** | `kyvelix-gate-runner wka18 --only api --artifact ART/` | same subcommand; curated `after/before/replaceWith`, `visualViewport`, `ResizeObserver`, `document.fonts`, EventTarget on performance/screen/fonts, on both DOM models |
| replay A==C | ✅ | `kyvelix-replay --engine ART/kyvelix …` | needs the loopback fixture corpus (generated under `/tmp/opencode`) |
| soak / scrape TTE / startup / retention | ✅ | `kyvelix-soak`, `kyvelix-scrape`, `kyvelix-gate-runner verify` | live sites only for TTE |
| WPT | ✅ corpus | `kyvelix-wpt` + frozen corpus | corpus is frozen in the CI archive |
| Test262 | ❌ source-only | `kyvelix-test262` (not shipped) | build from source; frozen corpus is in the CI archive |

Rule for future waves: a gate may only be quoted as "artifact-verified" if the
bin that computes it is one of the six shipped bins (or a `gate-runner`
subcommand). Otherwise write "source-only" and name the command actually run.

## Other runners

* `kyvelix-gate-runner` (no subcommand) — the 7 release gates
  (`--list`, `--only`, `--skip-missing`).
* `kyvelix-gate-runner w434` (alias `policy`) — the W434 extraction-resource
  policy gate from a release artifact (see above).
* `kyvelix-gate-runner hydration` (alias `wka18`) — the WKA18 hydration gate +
  API-surface gate from a release artifact (see above).
* `kyvelix-gate-runner durability` (alias `wka88`) — the `kyvelix scrape`
  durability gate (WKA88) from a release artifact (see above): 8-shape loopback
  corpus, exact classification counts, per-engine RSS plateau, fd/thread slope,
  orphan children, text-sha stability, wall budget, optional session arm.
* `kyvelix-soak --tabs 100` — soak driver (fixture corpus + per-tab table).
* `kyvelix-scrape --url … --runs N` — TTE benchmark with CSVs/JSON.
* `kyvelix-wpt`, `kyvelix-test262`, `kyvelix-replay` — corpus harnesses.

All runners honour `WPT_ENGINE_BIN` (engine pin) and
`WPT_ENGINE_VLIMIT_KB` (address-space cap), and always announce which engine
binary they measured.
