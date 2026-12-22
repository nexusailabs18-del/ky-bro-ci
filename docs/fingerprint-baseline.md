# Fingerprint baseline — KYVELIX vs Chrome-for-Testing 131 (wave 81, Agent C)

Permanent ours-vs-Chrome baseline for the 212-field CreepJS-style probe
(`tests/chrome-reference/probe-fingerprint.js` + `diff-fingerprint.js`),
run against **live sites** (not just the local fixture) on 2026-11-19.

- Reference: Chrome-for-Testing **131.0.6778.33**
  (`/mnt/temp/chrome-for-testing/chrome-linux64/chrome`, `--headless=new`).
- Engine: release build of the current tree, pinned at
  `/mnt/sharedata/worktrack/w81c-engine-kyvelix`.
- Captures: `tests/chrome-reference/chrome/w81c/*.json`,
  `tests/chrome-reference/ours/w81c/*.json`, diffs in
  `tests/chrome-reference/reports/w81c/*.md|json`.
- Both engines pinned to a 1280x720 viewport via
  `Emulation.setDeviceMetricsOverride`; KYVELIX ran **without**
  `KYVELIX_VIRTUAL_VIEWPORT` (that flag freezes `Math.random`/`Date`).

## Method

Two comparisons are reported, because the default persona (`chrome131-win11`)
intentionally differs from the Linux-headless reference host:

- **Table A — default persona vs stock reference** (same comparison the
  committed `reports/m6-fingerprint-diff.md` uses). Residual diffs here are
  mostly *persona-choice artifacts* (win11 vs Linux, LA vs UTC, RTX 3080 vs
  SwiftShader, 1920x1080 vs 800x600) — by design, Hard Constraint #3 holds.
- **Table B — persona-matched**: engine run with
  `--profile chrome131-headless-linux`, reference Chrome run with
  `TZ=America/New_York` (captures `chrome/w81c/*-tz.json`). This isolates
  *true engine gaps* from persona choice.

Live sites probed: `example.com`, `github.com`, `en.wikipedia.org`,
`browserleaks.com`, `webbrowsertools.com`, plus the local fixture
`http://127.0.0.1:9600/chrome-ref/fp-probe.html`. `abrahamjuliot.github.io/creepjs/`
and `bot.sannysoft.com` **crash the engine** (stack overflow in a
tokio worker while parsing their scripts — see Risks; jsrt/dom owner).

## Table A — default persona (chrome131-win11) vs stock Chrome ref, per site

| site | before match/div | after match/div | P0/P1/P2/P3 after |
|---|---|---|---|
| fixture (local) | 175 / 37 | **178 / 34** | 5 / 22 / 5 / 2 |
| example.com | 173 / 39 | **176 / 36** | 6 / 23 / 5 / 2 |
| github.com | 172 / 40 | **174 / 38** | 7 / 23 / 6 / 2 |
| wikipedia | 171 / 41 | **174 / 38** | 7 / 23 / 6 / 2 |
| browserleaks.com | 173 / 39 | **176 / 36** | 6 / 23 / 5 / 2 |
| webbrowsertools.com | 172 / 40 | **175 / 37** | 6 / 23 / 6 / 2 |

Before the w81c fixes, all 12 `WebGL.*` / `Canvas2D.*` fields returned
`__throw__:not a function` (canvas had no `getContext` at runtime); after,
**zero fields throw** — they are value-diffs at worst.

## Table B — persona-matched (headless-linux persona vs TZ-matched ref)

| site | before match/div | after match/div | P0/P1/P2/P3 after |
|---|---|---|---|
| fixture | 185 / 27 | **192 / 20** | 4 / 10 / 4 / 2 |
| example.com | — | **190 / 22** | 5 / 11 / 4 / 2 |

Fields fixed in the persona-matched comparison (were divergent before w81c):
`Date.toLocaleDateString`, `Date.toLocaleString`, `Date.toLocaleTimeString`,
`Intl.DateTimeFormat.resolvedOptions`, `WebGL.vendor`, `WebGL.params`,
`WebGL.extensions` — plus all `WebGL.*`/`Canvas2D.*` no longer throw
(`WebGL.pixelReadback` now returns `[51,102,153,255]`, byte-identical to
Chrome; `Canvas2D.toDataURL` returns a valid PNG data URL).

## Fixes landed in w81c (all in `crates/fp`, markers `KYVELIX-W81C`)

1. **`Date.prototype.toString` rebuilt** (`prelude.rs`): the old regex was
   double-escaped in the Rust raw string (`\\d`) so it never matched — the
   zone parenthetical was dropped and host-UTC wall time was labelled with
   the persona offset (self-contradiction). Now renders persona-zone wall
   clock + `GMT±hhmm (Long Zone Name)`: `new Date(0).toString()` →
   `Wed Dec 31 1969 16:00:00 GMT-0800 (Pacific Standard Time)` —
   byte-identical to Chrome in the same zone.
2. **`toLocale*` / `Intl.DateTimeFormat.format`** now render in the persona
   zone via a shared `__kyvelix_local_date(t)` helper (were host-local).
3. **`__kyvelix_tz_offset` sign normalized** — persona stores local-UTC
   (LA=-480), the prelude globals use getTimezoneOffset convention
   (LA=+480); negated at the Rust binding so table/`set_timezone`/`offset_at`
   all agree.
4. **`document.hidden` / `visibilityState`** defined as accessors on
   `HTMLDocument.prototype` **and** `Document.prototype` (were instance-only
   and lost on cross-origin navigations — `document.hidden === undefined` on
   github.com, a scored tell).
5. **Canvas/WebGL surface fallback + behavior patches** (`prelude.rs` 7b/7c):
   when the DOM shim's classes are absent the fp prelude now defines
   `WebGLRenderingContext`/`WebGL2RenderingContext`/2D context classes;
   unconditionally it installs GL constants, a persona-aware params table
   (SwiftShader vs desktop GPU, `Int32Array` ranges like real WebGL),
   solid-clear `readPixels`, `WEBGL_debug_renderer_info` with real
   `UNMASKED_*` constants, persona-aware `getSupportedExtensions`, a small
   deterministic software canvas (fillRect/fillText/path-fill with
   multiply, getImageData/putImageData, measureText) and a real PNG encoder
   for `toDataURL`. The existing section-9 noise hook still applies on top.
6. **`navigator.connection` rtt 50 → 100** (modal Chrome value on live sites).
7. **Headless persona `unmasked_vendor`** `"Google"` → `"Google Inc. (Google)"`
   (`persona.rs`) — matches Chrome's `UNMASKED_VENDOR_WEBGL` for SwiftShader.
8. **Intl shim `resolvedOptions`** omits `hour12` unless explicitly requested
   (Chrome's date-only default has no `hour12` key).
9. **fp-prelude helpers no longer leak onto `globalThis`** (`__kyPng` etc.
   are closure-local now).
10. `tests/chrome-reference/probe-fingerprint.js`: Chrome `--user-data-dir`
    is now per-wave (`KYVELIX_CHROME_PROFILE_DIR`) so concurrent waves never
    share a locked profile.

## Remaining divergences (ranked by detection impact) and owners

| rank | field(s) | ours vs Chrome | owner / note |
|---|---|---|---|
| P0 | `misc.globalThis.keys` / `window.keys` | 616 vs 1156 own globals; **~171 extra non-standard globals leak** (`__ky*`, `__kyvelix_*`, `__evDispatch`, `_listeners`, `GLOBAL`, `d`, `t`, …) and ~707 standard ones missing (WebGPU `GPU*`, WebRTC `RTC*`, WebAudio `Audio*`, ~100 `SVG*Element`, IDB, CSSOM, media, XR, USB/HID…) | **cdp/dom prelude** (`crates/cdp/src/prelude.js`): Symbol-key or delete all internal globals; add the missing API surface. The `__ky*` leak is the single most detectable tell. |
| P0 | `Error.stack.format` | format Chrome-identical; only line:col differs (`227:11` vs `226:16` — QuickJS points at the object, V8 at the property) | jsrt (vendored quickjs C) |
| P0 | `navigator.appVersion` / `userAgent` | ref has `HeadlessChrome/131.0.0.0`, ours claims headed `Chrome/131.0.6778.33` | **accepted headful-lie divergence** (linter forbids the HeadlessChrome token; W80B) |
| P1 | `screen.*`, `window.outerHeight/screenX/Y` | persona 1920x1080/808/0 vs ref headless 800x600/720/10 | persona choice (win11) — by design |
| P1 | `document.documentElement.clientWidth` | 1280 vs 1265 (Chrome subtracts the 15px scrollbar) | **layout** crate |
| P1 | `CSS.computed.body/html` on styled pages | page stylesheet not reflected in computed style (fixture 404 matches: `"Times New Roman"`) | **css** crate (cascade in getComputedStyle) |
| P1 | `Canvas2D.textHash/geometryHash/fontMetrics` | hashes differ (no real font rasterizer/AA) | readme §17, out of scope; API surface now complete |
| P2 | `navigator.connection.downlink` | static 10 vs Chrome's measured 1.45–10 | persona-static; acceptable |
| P2 | `navigator.hardwareConcurrency` / `languages` | persona 8 / `["en-US","en"]` vs host 12 / `["en-US"]` | persona choice |
| P3 | `Math.random.*` | samples differ (expected — random) | entropy governor working |

## Reproduce

```bash
# fixture server + engine (NO KYVELIX_VIRTUAL_VIEWPORT)
node tests/chrome-reference/fixture-server.js --port 9600 &
kyvelix --remote-debugging-port 9433 --headless &          # default win11
kyvelix --remote-debugging-port 9434 --headless --profile chrome131-headless-linux &

# stock reference
KYVELIX_CHROMEREF_PROBE_URL=https://example.com \
  node tests/chrome-reference/probe-fingerprint.js --engine chrome --out tests/chrome-reference/chrome/w81c/example.json
# persona-matched reference (TZ matches the headless persona)
TZ=America/New_York KYVELIX_CHROMEREF_PROBE_URL=http://127.0.0.1:9600/chrome-ref/fp-probe.html \
  node tests/chrome-reference/probe-fingerprint.js --engine chrome --out tests/chrome-reference/chrome/w81c/fixture-tz.json

# ours
KYVELIX_CHROMEREF_PROBE_URL=https://example.com \
  node tests/chrome-reference/probe-fingerprint.js --engine kyvelix --cdp ws://127.0.0.1:9433/devtools/browser/<id> --out tests/chrome-reference/ours/w81c/example-final2.json

node tests/chrome-reference/diff-fingerprint.js --chrome tests/chrome-reference/chrome/w81c/example.json --ours tests/chrome-reference/ours/w81c/example-final2.json --out-md tests/chrome-reference/reports/w81c/example-final2-diff.md
```

## Risks / notes

- **Engine crash on heavy detector pages**: navigating to
  `abrahamjuliot.github.io/creepjs/` and `bot.sannysoft.com/` aborts the
  engine with `thread 'tokio-rt-worker' has overflowed its stack` (the known
  tokenizer/deep-recursion bug class). jsrt/dom owner — this blocks the
  CreepJS-style live baseline on exactly the pages that matter.
- Live-site runs are inherently noisy (Chrome's `navigator.connection` is
  measured per run; page scripts add globals — Chrome's count grows to
  1156–1233 on live pages, ours to 616–793).
- `cargo build` in the shared tree can transiently fail while other wave
  agents edit `crates/net` — retry; do not "fix" net from this wave.
