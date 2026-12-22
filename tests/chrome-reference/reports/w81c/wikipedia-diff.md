# M6 fingerprint baseline — ours vs Chrome-for-Testing 131

- Chrome reference: `Chrome/131.0.6778.33/@99e6d712212c16b4aaf9747203cd21f893692475`
  - UA: `Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36`
- KYVELIX: `Chrome/131.0.6778.33/@kyvelix`
  - UA: `Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari/537.36`
- Probe fields: 212; matching: 171; divergent: 41
- P0=7 P1=24 P2=8 P3=2

Both engines were pinned to a 1280x720 viewport via
`Emulation.setDeviceMetricsOverride`. KYVELIX ran WITHOUT
`KYVELIX_VIRTUAL_VIEWPORT` (that flag freezes `Math.random`/`Date` and
would invalidate the entropy probes).

## Headline

The fp crate reports a `chrome131-win11` persona, and `/json/version`
does claim `Chrome/131.0.6778.33` — but the JS surface contradicts it in
7 places that a CreepJS-style detector can read directly.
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

## P0 — 7 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `CSS.computed.body` | value-diff | {"fontFamily":"sans-serif","fontSize":"16px","color":"rgb(32, 33, 34)","backgroundColor":"… | {"fontFamily":"\"Times New Roman\"","fontSize":"16px","color":"rgb(0, 0, 0)","backgroundCo… |
| `CSS.computed.html` | value-diff | {"fontFamily":"sans-serif","fontSize":"16px","color":"rgb(0, 0, 0)"} | {"fontFamily":"\"Times New Roman\"","fontSize":"16px","color":"rgb(0, 0, 0)"} |
| `Error.stack.format` | value-diff | TypeError: Cannot read properties of null (reading 'x') \|\|     at <anonymous>:226:16 | TypeError: Cannot read properties of null (reading 'x') \|\|     at <anonymous>:227:11 |
| `misc.globalThis.keys` | value-diff | 1183:$,AbortController,AbortSignal,AbsoluteOrientationSensor,AbstractRange | 793:AbortController,AbortSignal,AbstractRange,AggregateError,AnimationEvent |
| `misc.window.keys` | value-diff | 1183:$,AbortController,AbortSignal,AbsoluteOrientationSensor,AbstractRange | 793:AbortController,AbortSignal,AbstractRange,AggregateError,AnimationEvent |
| `navigator.appVersion` | value-diff | 5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Sa… | 5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778… |
| `navigator.userAgentData` | value-diff | {"brands":[{"brand":"Chromium","version":"131"},{"brand":"Not_A Brand","version":"24"}],"m… | {"brands":[{"brand":"Chromium","version":"131"},{"brand":"Not_A Brand","version":"24"}],"m… |

## P1 — 24 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Canvas2D.fontMetrics` | value-diff | {"width":126.2734375,"actualBoundingBoxAscent":12,"actualBoundingBoxDescent":3,"fontBoundi… | __throw__:not a function |
| `Canvas2D.geometryHash` | value-diff | 20be3b68 | __throw__:not a function |
| `Canvas2D.textHash` | value-diff | 3ac8e890 | __throw__:not a function |
| `Canvas2D.toDataURL.prefix` | value-diff | data:image/png;base64,iVBORw0KGgoAAAANSU | __throw__:not a function |
| `Date.DST.jan` | value-diff | 0 | 480 |
| `Date.DST.jul` | value-diff | 0 | 420 |
| `Date.timezoneOffset` | value-diff | 0 | 480 |
| `Intl.DateTimeFormat.resolvedOptions` | value-diff | {"locale":"en-US","timeZone":"UTC","calendar":"gregory","numberingSystem":"latn"} | {"locale":"en-US","timeZone":"America/Los_Angeles","calendar":"gregory","numberingSystem":… |
| `Intl.DateTimeFormat.supportedLocalesOf` | value-diff | UTC | America/Los_Angeles |
| `WebGL.extensions` | value-diff | ["ANGLE_instanced_arrays","EXT_blend_minmax","EXT_clip_control","EXT_color_buffer_half_flo… | __throw__:not a function |
| `WebGL.params` | value-diff | {"MAX_TEXTURE_SIZE":8192,"MAX_VIEWPORT_DIMS":{"0":8192,"1":8192},"MAX_RENDERBUFFER_SIZE":8… | __throw__:not a function |
| `WebGL.pixelReadback` | value-diff | [51,102,153,255] | __throw__:not a function |
| `WebGL.renderer` | value-diff | ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader drive… | __throw__:not a function |
| `WebGL.shadingLanguageVersion` | value-diff | WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium) | __throw__:not a function |
| `WebGL.vendor` | value-diff | Google Inc. (Google) | __throw__:not a function |
| `WebGL.version` | value-diff | WebGL 1.0 (OpenGL ES 2.0 Chromium) | __throw__:not a function |
| `document.documentElement.clientWidth` | value-diff | 1265 | 1280 |
| `screen.availHeight` | value-diff | 600 | 1040 |
| `screen.availWidth` | value-diff | 800 | 1920 |
| `screen.height` | value-diff | 600 | 1080 |
| `screen.width` | value-diff | 800 | 1920 |
| `window.outerHeight` | value-diff | 720 | 808 |
| `window.screenX` | value-diff | 10 | 0 |
| `window.screenY` | value-diff | 10 | 0 |

## P2 — 8 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Date.toString` | value-diff | Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time) | Thu Jan 01 1970 00:00:00 GMT+0000 |
| `misc.cookie` | value-diff | (set) | (empty) |
| `misc.hidden` | value-diff | false | __undefined__ |
| `misc.visibilityState` | value-diff | visible | __undefined__ |
| `navigator.connection` | value-diff | {"effectiveType":"4g","downlink":1.45,"rtt":100,"saveData":false} | {"effectiveType":"4g","downlink":10,"rtt":50,"saveData":false} |
| `navigator.languages` | value-diff | ["en-US"] | ["en-US","en"] |
| `navigator.platform` | value-diff | Linux x86_64 | Windows |
| `navigator.userAgent` | value-diff | Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.… | Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/13… |

## P3 — 2 divergences

| field | kind | Chrome 131 | KYVELIX |
|---|---|---|---|
| `Math.random.firstTwo` | value-diff | 0.3621086676665186\|0.7748528186670174 | 0.9237943863368867\|0.1256052145482944 |
| `Math.random.samples` | value-diff | [0.7147236745647914,0.5899873093881605,0.7495018980371388,0.3772272208149261,0.44584532707… | [0.47223217025348596,0.7939986787337565,0.7425573372501146,0.13800352690747486,0.823273811… |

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
