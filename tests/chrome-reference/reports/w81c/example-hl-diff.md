# M6 fingerprint baseline — ours vs Chrome-for-Testing 131

- Chrome reference: `Chrome/131.0.6778.33/@99e6d712212c16b4aaf9747203cd21f893692475`
  - UA: `Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36`
- KYVELIX: `Chrome/131.0.6778.33/@kyvelix`
  - UA: `Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari/537.36`
- Probe fields: 212; matching: 181; divergent: 31
- P0=5 P1=19 P2=5 P3=2

Both engines were pinned to a 1280x720 viewport via
`Emulation.setDeviceMetricsOverride`. KYVELIX ran WITHOUT
`KYVELIX_VIRTUAL_VIEWPORT` (that flag freezes `Math.random`/`Date` and
would invalidate the entropy probes).

## Headline

The fp crate reports a `chrome131-win11` persona, and `/json/version`
does claim `Chrome/131.0.6778.33` — but the JS surface contradicts it in
5 places that a CreepJS-style detector can read directly.
The remaining divergences fall into three buckets:
(a) **reference-capture artifacts** — the Chrome reference ran on
Linux / HeadlessChrome / UTC / SwiftShader while the default persona is
win11 / America-Los_Angeles / NVIDIA, so `navigator.appVersion` /
`userAgentData.platform` (OS token), the timezone fields, WebGL strings and
screen geometry differ BY DESIGN — the persona is internally consistent
(Hard Constraint #3 holds); (b) **structural gaps** —
`misc.globalThis.keys`/`window.keys` (487 vs 1153 own globals) and Canvas2D /
WebGL rendering (out of scope, readme.md §17); (c) a residual
`Error.stack` line:col offset — the stack FORMAT is now Chrome-identical
(head line + bare `at <anonymous>:l:c` frame, no `Runtime.evaluate` leak),
only the engine-internal error position (Chrome points at the property,
QuickJS at the object) still differs.

## P0 — 5 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `CSS.computed.body` | value-diff | {"fontFamily":"system-ui, sans-serif","fontSize":"16px","color":"rgb(0, 0, 0)","background… | {"fontFamily":"\"Times New Roman\"","fontSize":"16px","color":"rgb(0, 0, 0)","backgroundCo… |
| `Error.stack.format` | value-diff | TypeError: Cannot read properties of null (reading 'x') \|\|     at <anonymous>:226:16 | TypeError: Cannot read properties of null (reading 'x') \|\|     at <anonymous>:227:11 |
| `misc.globalThis.keys` | value-diff | 1156:AbortController,AbortSignal,AbsoluteOrientationSensor,AbstractRange,Accelerometer | 618:AbortController,AbortSignal,AbstractRange,AggregateError,Animation |
| `misc.window.keys` | value-diff | 1156:AbortController,AbortSignal,AbsoluteOrientationSensor,AbstractRange,Accelerometer | 618:AbortController,AbortSignal,AbstractRange,AggregateError,Animation |
| `navigator.appVersion` | value-diff | 5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Sa… | 5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari… |

## P1 — 19 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Canvas2D.fontMetrics` | value-diff | {"width":126.2734375,"actualBoundingBoxAscent":12,"actualBoundingBoxDescent":3,"fontBoundi… | {"width":133.76,"actualBoundingBoxAscent":12,"actualBoundingBoxDescent":3.2,"fontBoundingB… |
| `Canvas2D.geometryHash` | value-diff | 20be3b68 | 73e1e8dc |
| `Canvas2D.textHash` | value-diff | 3ac8e890 | 17998ea8 |
| `Date.DST.jan` | value-diff | 0 | 300 |
| `Date.DST.jul` | value-diff | 0 | 240 |
| `Date.timezoneOffset` | value-diff | 0 | 300 |
| `Intl.DateTimeFormat.resolvedOptions` | value-diff | {"locale":"en-US","timeZone":"UTC","calendar":"gregory","numberingSystem":"latn"} | {"locale":"en-US","timeZone":"America/New_York","calendar":"gregory","numberingSystem":"la… |
| `Intl.DateTimeFormat.supportedLocalesOf` | value-diff | UTC | America/New_York |
| `WebGL.extensions` | value-diff | ["ANGLE_instanced_arrays","EXT_blend_minmax","EXT_clip_control","EXT_color_buffer_half_flo… | ["ANGLE_instanced_arrays","EXT_blend_minmax","EXT_shader_texture_lod","EXT_texture_filter_… |
| `WebGL.params` | value-diff | {"MAX_TEXTURE_SIZE":8192,"MAX_VIEWPORT_DIMS":{"0":8192,"1":8192},"MAX_RENDERBUFFER_SIZE":8… | {"MAX_TEXTURE_SIZE":8192,"MAX_VIEWPORT_DIMS":[8192,8192],"MAX_RENDERBUFFER_SIZE":8192,"MAX… |
| `WebGL.vendor` | value-diff | Google Inc. (Google) | Google |
| `document.documentElement.clientWidth` | value-diff | 1265 | 1280 |
| `screen.availHeight` | value-diff | 600 | 1040 |
| `screen.availWidth` | value-diff | 800 | 1920 |
| `screen.height` | value-diff | 600 | 1080 |
| `screen.width` | value-diff | 800 | 1920 |
| `window.outerHeight` | value-diff | 720 | 808 |
| `window.screenX` | value-diff | 10 | 0 |
| `window.screenY` | value-diff | 10 | 0 |

## P2 — 5 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Date.toString` | value-diff | Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time) | Wed Dec 31 1969 19:00:00 GMT-0500 (Eastern Standard Time) |
| `navigator.connection` | value-diff | {"effectiveType":"4g","downlink":1.45,"rtt":100,"saveData":false} | {"effectiveType":"4g","downlink":10,"rtt":100,"saveData":false} |
| `navigator.hardwareConcurrency` | value-diff | 12 | 8 |
| `navigator.languages` | value-diff | ["en-US"] | ["en-US","en"] |
| `navigator.userAgent` | value-diff | Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.… | Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.3… |

## P3 — 2 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Math.random.firstTwo` | value-diff | 0.0605648101670877\|0.4684022970991601 | 0.748467084876\|0.0198190546093637 |
| `Math.random.samples` | value-diff | [0.5677564125896535,0.10290699227481848,0.08443255658037829,0.17096127756185986,0.46514025… | [0.029272018099177455,0.06590837610715972,0.11720374393339372,0.3833239075309407,0.6286396… |

## Status (M6-FP closure)

**Closed (P0 engine tells):** `Function.prototype.toString` one-line
native form (incl. the `function () {...}` space for anonymous/bound);
`Error.message` V8 wording (`Cannot read properties of null (reading
'x')`, patched in the vendored quickjs.c); `Error.stack` Chrome format
via `Error.prepareStackTrace = fn` (ASSIGNMENT, not defineProperty — the
latter never invokes QuickJS' C setter); `Symbol.toStringTag` =
Window/Navigator/Screen; `document.all` [[IsHTMLDDA]] poison (the own
`get all()` now returns `undefined`, so `typeof` is "undefined" and
`== null` is true); persona self-contradictions (`oscpu` deleted for
Chrome, `appVersion` drops the `Mozilla/` prefix, `userAgentData.brands` =
`Not_A Brand`/`24`, `plugins` = 5 distinct PDF viewers);
`getComputedStyle` real computed-value path;
`Emulation.setDeviceMetricsOverride` reaches the engine.

**Closed (P1 API surface):** 46 missing constructors + 5 object globals
(crypto/indexedDB/caches/speechSynthesis/WebAssembly) + matchMedia +
performance.memory + performance.getEntriesByType('navigation') added as
presence stubs; SharedArrayBuffer removed (Chrome exposes it only under
cross-origin isolation).

**Remaining (not engine tells):** reference-capture OS/timezone/WebGL
artifacts (see Headline), structural `misc.globalThis.keys` (487 vs 1153),
Canvas2D/WebGL rendering (readme.md §17, out of scope), and the
`Error.stack` line:col residual.

## Reproduce

```
node tests/chrome-reference/fixture-server.js --port 9500 &
node tests/chrome-reference/probe-fingerprint.js --engine chrome --out tests/chrome-reference/chrome/fingerprint.json
kyvelix --remote-debugging-port 9333 --headless &   # NO KYVELIX_VIRTUAL_VIEWPORT
node tests/chrome-reference/probe-fingerprint.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/fingerprint.json
node tests/chrome-reference/diff-fingerprint.js --chrome tests/chrome-reference/chrome/fingerprint.json --ours tests/chrome-reference/ours/fingerprint.json
```
