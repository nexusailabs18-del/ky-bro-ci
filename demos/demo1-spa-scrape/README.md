# Demo 1 — SPA scrape (stock Playwright, zero patches)

**Status: WORKS (verified, exit code 0).**

A JS-heavy local SPA fixture (`fixture.html`, renders 12 products entirely
client-side with simulated latency, pagination and a cart) is scraped by a
completely unmodified Playwright 1.49 client.

## Run

```sh
/tmp/opencode/kyvelix-demo --remote-debugging-port=9666 &
sleep 2
cd kyvelix/demos/demo1-spa-scrape
timeout 120 node scrape.js
kill %1 2>/dev/null
```

## Verified result (2026-10-13, debug binary)

Exit code **0 — PASS**. Engine gaps G1/G2 fixed (see WORKTRACK.md "Post-G1/G2
verification"): demo1 scrapes 12 products + cart count via stock Playwright.

- **G1 (fixed):** Playwright `page.goto` → `Frame has been detached` — main
  frame id must equal target id; `Runtime.evaluate` stash fallback + exception
  details fixed.
- **G2 (fixed):** `commit_navigation` executes inline scripts in the JS context
  after DOM parse, with `location` defined.
