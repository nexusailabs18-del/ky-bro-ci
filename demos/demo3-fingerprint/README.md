# Demo 3 — fingerprint-replica-lite

**Status: WORKS (verified, exit 0).**

`probe.js` runs a common bot-detection probe suite (navigator props, screen,
timezone, plugin consistency, `navigator.webdriver`, UA↔platform match,
`window.chrome`) inside a KYVELIX page context with the default injected
fingerprint prelude (fp crate, `Chrome131Win11` persona) and reports a
consistency score. `fixture.html` is the canonical self-running probe page
(kept for when navigation script-execution lands; see demo1 gap G2) — the
same probes are currently injected via `Runtime.evaluate`.

## Run

```sh
/tmp/opencode/kyvelix-demo --remote-debugging-port=9666 &
sleep 2
cd kyvelix/demos/demo3-fingerprint
timeout 120 node probe.js
kill %1 2>/dev/null
```

## Verified result (2026-10-13, debug binary)

`DEMO 3 PASS`, consistency score **70% (7/10)**, all 5 critical checks green:

- PASS: `webdriver=false`, UA = Chrome/131 Windows, UA↔platform match,
  languages, `window.chrome`, hardwareConcurrency=12, viewport 1920x1040
- FAIL (engine gaps, non-critical): `screen` undefined, `Intl` undefined
  (no timezone probe possible), `navigator.plugins`/`mimeTypes` undefined
