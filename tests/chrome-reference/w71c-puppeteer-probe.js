#!/usr/bin/env node
// KYVELIX-W71C — engine-only probe: drive the pinned engine with plain
// puppeteer-core (newPage + goto, NO runner CDP sequence) and dump the
// iframe/harness state of a WPT page. Isolates engine behavior from the
// runner's CDP flow.
// Usage: node tests/chrome-reference/w71c-puppeteer-probe.js <url>
// Env: WPT_ENGINE_BIN, PROBE_CDP_PORT (default 9778), KYVELIX_WPT_PORT (9773)
'use strict';
const { spawn } = require('child_process');
const path = require('path');
const URL_ = process.argv[2] || 'http://127.0.0.1:9773/dom/ranges/Range-insertNode.html';
const ENGINE = process.env.WPT_ENGINE_BIN || '/mnt/sharedata/worktrack/wpt-w69-engine-kyvelix';
const CDP_PORT = parseInt(process.env.PROBE_CDP_PORT || '9778', 10);
const WPT_PORT = process.env.KYVELIX_WPT_PORT || '9773';

async function main() {
  const env = { ...process.env, KYVELIX_WPT_PORT: WPT_PORT, KYVELIX_WPT_CDP_PORT: String(CDP_PORT) };
  const child = spawn('bash', ['-c', `ulimit -v 1048576; exec ${ENGINE} --remote-debugging-port ${CDP_PORT}`], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let wsUrl = null;
  await new Promise((res, rej) => {
    const to = setTimeout(() => rej(new Error('boot timeout')), 10000);
    child.stdout.on('data', d => {
      for (const line of d.toString().split('\n')) {
        if (line.includes('DevTools listening on')) {
          const i = line.indexOf('ws://');
          if (i >= 0) { wsUrl = line.slice(i).trim().split(/\s+/)[0]; clearTimeout(to); res(); return; }
        }
      }
    });
  });
  const puppeteer = require(path.join(__dirname, '..', '..', 'node_modules', 'puppeteer-core'));
  const browser = await puppeteer.connect({ browserWSEndpoint: wsUrl, defaultViewport: null });
  const page = await browser.newPage();
  page.on('console', m => console.log('CONSOLE:', m.text().slice(0, 300)));
  page.on('pageerror', e => console.log('PAGEERROR:', String(e).slice(0, 300)));
  await page.goto(URL_, { timeout: 30000, waitUntil: 'load' }).catch(e => console.log('GOTO:', String(e).slice(0, 120)));
  // wait for harness completion
  let harness = null;
  for (let i = 0; i < 225; i++) {
    await new Promise(r => setTimeout(r, 200));
    harness = await page.evaluate(() => (typeof window.__kyvelix_results !== 'undefined') ? window.__kyvelix_results : null).catch(() => null);
    if (harness && harness.complete) break;
  }
  console.log('HARNESS:', harness ? `status=${harness.status} tests=${(harness.tests || []).length} complete=${harness.complete}` : 'NONE');
  if (harness && harness.tests) {
    const f = harness.tests.find(t => t.status !== 0);
    if (f) console.log('FIRSTFAIL:', JSON.stringify(f).slice(0, 250));
  }
  const state = await page.evaluate(() => JSON.stringify({
    iframes: Array.prototype.map.call(document.querySelectorAll('iframe'), function (f) {
      var cd = null; try { cd = f.contentDocument; } catch (e) {}
      return {
        src: f.src, docEl: cd && cd.documentElement ? cd.documentElement.nodeName : 'NULL',
        kids: cd ? cd.childNodes.length : -1,
        kidsDetail: cd ? Array.prototype.map.call(cd.childNodes, c => c.nodeType + ':' + c.nodeName) : null,
      };
    }),
    refDoc: (function () { try { return referenceDoc.documentElement ? referenceDoc.documentElement.nodeName : 'NULL'; } catch (e) { return 'ERR'; } })(),
    paras0: (function () { try { return paras[0].firstChild ? 'text' : 'NULL'; } catch (e) { return 'ERR'; } })(),
  })).catch(e => 'EVALERR ' + e);
  console.log('STATE:', state);
  const extra = process.argv[3];
  if (extra) {
    const ev = await page.evaluate(extra).catch(e => 'EVALERR ' + e);
    console.log('EVAL:', typeof ev === 'string' ? ev : JSON.stringify(ev));
  }
  await browser.disconnect().catch(() => {});
  child.kill('SIGKILL');
  process.exit(0);
}
main().catch(e => { console.error('PROBE ERROR:', e); process.exit(1); });
