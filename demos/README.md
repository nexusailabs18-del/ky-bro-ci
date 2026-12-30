# KYVELIX demos (M12 acceptance)

All demos run against a locally built engine binary on CDP port **9666**:

```sh
kyvelix --remote-debugging-port=9666 &
sleep 2
# …run a demo…
kill %1 2>/dev/null
```

Node scripts resolve `playwright-core` from `kyvelix/node_modules` — run them
from inside each demo directory. Wrap runs in `timeout 120`.

| Demo | Description | Status | Run |
|---|---|---|---|
| [demo1-spa-scrape](demo1-spa-scrape/) | Stock Playwright 1.49 (zero patches) scrapes a JS-heavy local SPA fixture | **WORKS** (exit 0; 12 products + cart count scraped via stock Playwright — G2 fixed, re-verified 2026-12-30) | `cd demo1-spa-scrape && timeout 120 node scrape.js` |
| [demo2-pipeline](demo2-pipeline/) | **Pending external pipeline service** — scout/fanout frozen (AGENTS.md direction change) | PENDING | — |
| [demo3-fingerprint](demo3-fingerprint/) | Local fingerprint-replica-lite: bot-detection probes scored against the injected persona prelude | **WORKS** (exit 0, score 100% (10/10), all critical checks green — re-measured 2026-12-30) | `cd demo3-fingerprint && timeout 120 node probe.js` |
| [demo4-persona-rotation](demo4-persona-rotation/) | Rotates 5 personas across CDP sessions (Emulation overrides), emits `dashboard.html` | **WORKS** (exit 0, 5/5 rotated) | `cd demo4-persona-rotation && timeout 120 node rotate.js` |
