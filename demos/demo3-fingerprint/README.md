# Demo 3 — fingerprint-replica-lite

**Status: WORKS (verified, exit 0).**

`probe.js` runs a common bot-detection probe suite (navigator props, screen,
timezone, plugin consistency, `navigator.webdriver`, UA↔platform match,
`window.chrome`) inside a KYVELIX page context with the default injected
fingerprint prelude (fp crate, `Chrome131Win11` persona) and reports a
consistency score. `fixture.html` is the canonical self-running probe page;
the same probes are injected here via `Runtime.evaluate` (navigation
script-execution landed with demo1's G2 fix).

## Run

```sh
/tmp/opencode/kyvelix-demo --remote-debugging-port=9666 &
sleep 2
cd kyvelix/demos/demo3-fingerprint
timeout 120 node probe.js
kill %1 2>/dev/null
```

## Verified result (2026-12-30, shipped artifact `80103798…`)

`DEMO 3 PASS`, consistency score **100% (10/10)**, all 5 critical checks green:

- PASS: `webdriver=false`, UA = Chrome/131 Windows, UA↔platform match,
  languages, `window.chrome`, hardwareConcurrency=12, viewport 1920x1040
- PASS: `screen` defined (`1920x1080x24`), `Intl` timezone resolved
  (`America/Los_Angeles`), `navigator.plugins` 5 / `mimeTypes` 2
