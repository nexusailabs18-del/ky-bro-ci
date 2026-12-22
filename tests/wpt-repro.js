#!/usr/bin/env node
// wpt-repro.js — safely reproduce the dom-parser OOM bug on WPT corpus files.
//
// Usage: node tests/wpt-repro.js <relative-path-under-wpt-root> [more-paths...]
//   (e.g. node tests/wpt-repro.js html/syntax/parsing/DOMContentLoaded-defer.html)
//
// Expects: engine already running under a memory cap (ulimit -v) on port 9443,
// and a static file server on port 9444 rooted at third_party/wpt
// (python3 -m http.server 9444 -d third_party/wpt).
// Navigates to each file, prints PASS (engine survived) or the engine's
// demise (crash/timeout = killer input).

const path = require('path');
const puppeteer = require(path.join(__dirname, '..', 'node_modules', 'puppeteer-core'));

const CDP_PORT = process.env.CDP_PORT || 9443;
const SRV_PORT = process.env.SRV_PORT || 9444;

async function main() {
  const files = process.argv.slice(2);
  if (files.length === 0) {
    console.error('usage: node tests/wpt-repro.js <wpt-relative-path>...');
    process.exit(2);
  }
  const browser = await puppeteer.connect({
    browserURL: `http://127.0.0.1:${CDP_PORT}`,
    defaultViewport: null,
  });
  let killed = 0;
  for (const f of files) {
    const url = `http://127.0.0.1:${SRV_PORT}/${f}`;
    const page = await browser.newPage();
    const t0 = Date.now();
    try {
      await page.goto(url, { timeout: 20000 });
      const ms = Date.now() - t0;
      console.log(`SURVIVED ${ms}ms  ${f}`);
    } catch (e) {
      const msg = String(e && e.message || e);
      if (/Target closed|Session closed|Protocol error|ECONNREFUSED/i.test(msg)) {
        console.log(`KILLER  ${f}  (engine died: ${msg.slice(0, 80)})`);
        killed++;
        break; // engine is gone; stop
      }
      console.log(`NAVFAIL ${f}  ${msg.slice(0, 80)}`);
    } finally {
      try { await page.close(); } catch (_) {}
    }
  }
  try { await browser.disconnect(); } catch (_) {}
  process.exit(killed > 0 ? 1 : 0);
}

main().catch((e) => { console.error('repro driver error:', e); process.exit(2); });
