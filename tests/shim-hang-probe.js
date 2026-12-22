#!/usr/bin/env node
// shim-hang-probe.js — bisect which JS step hangs the engine on the WPT
// template foster-parenting tests. Engine must run under ulimit -v (safety).
// Usage: node tests/shim-hang-probe.js   (engine on CDP_PORT, default 9443)

const path = require('path');
const puppeteer = require(path.join(__dirname, '..', 'node_modules', 'puppeteer-core'));

const CDP_PORT = process.env.CDP_PORT || 9443;

const INNER1 = `'<div id="tmplParent">' +
  '<template id="tmpl1">' +
    '<div id="fosterParent">' +
      '<table id="tbl">' +
        '<tr><td>Cell 1</td></tr>' +
        '<div id="orphanDiv">Orphan div content</div>' +
        '<tr><td>Cell 2</td></tr>' +
      '</table>' +
    '</div>' +
  '</template>' +
'</div>'`;

const STEPS = [
  ["results summary", `JSON.stringify((typeof window.__kyvelix_results !== 'undefined') ? { c: window.__kyvelix_results.complete, s: window.__kyvelix_results.status, total: window.__kyvelix_results.tests.length, pass: window.__kyvelix_results.tests.filter(t => t.status === 0).length, fail: window.__kyvelix_results.tests.filter(t => t.status === 1).length, timeout: window.__kyvelix_results.tests.filter(t => t.status === 2).length } : null)`],
  ["failing subtests", `JSON.stringify(window.__kyvelix_results.tests.filter(t => t.status !== 0).map(t => ({n: t.name.slice(0,70), m: String(t.message).slice(0,220)})))`],
];

function withTimeout(p, ms, label) {
  return Promise.race([
    p,
    new Promise((_, rej) => setTimeout(() => rej(new Error(`STEP HUNG: ${label}`)), ms)),
  ]);
}

async function main() {
  const browser = await puppeteer.connect({ browserURL: `http://127.0.0.1:${CDP_PORT}`, defaultViewport: null });
  const page = await browser.newPage();
  if (process.env.PROBE_URL) {
    await page.evaluateOnNewDocument(`(function() {
      globalThis.__callLog = [];
      ['furthestAncestor','nextNode','myCloneContents','assertNodesEqual','indexOf','assert_equals','assert_true','assert_array_equals','assert_throws_dom'].forEach(function(n) {
        var o = globalThis[n];
        if (typeof o !== 'function') { globalThis.__callLog.push('MISSING:' + n + ':' + typeof o); return; }
        globalThis[n] = function() { globalThis.__callLog.push(n); return o.apply(this, arguments); };
      });
      var occ = globalThis.Range && globalThis.Range.prototype && globalThis.Range.prototype.cloneContents;
      if (occ) globalThis.Range.prototype.cloneContents = function() { globalThis.__callLog.push('cloneContents'); return occ.apply(this, arguments); };
      var oie = globalThis.Node && globalThis.Node.prototype && globalThis.Node.prototype.isEqualNode;
      if (oie) globalThis.Node.prototype.isEqualNode = function() { globalThis.__callLog.push('isEqualNode'); return oie.apply(this, arguments); };
    })()`);
    await withTimeout(page.goto(process.env.PROBE_URL), 15000, 'goto');
    // Drive the engine's event loop like the WPT runner does: continuous
    // polling pumps timers (the load-event chain advances per pump — a
    // silent wait stalls the chain mid-flight).
    for (let i = 0; i < 60; i++) {
      const r = await withTimeout(page.evaluate(`JSON.stringify((typeof window.__kyvelix_results !== 'undefined') ? { c: window.__kyvelix_results.complete, s: window.__kyvelix_results.status, f: window.__kyvelix_results.tests.filter(t => t.status === 1).length } : null)`), 5000, 'poll');
      const st = JSON.parse(r || 'null');
      if (st && st.c) { console.log(`poll complete after ${i + 1} pumps: ${r}`); break; }
      await new Promise(res => setTimeout(res, 200));
    }
  }
  for (const [label, expr] of STEPS) {
    try {
      const r = await withTimeout(page.evaluate(expr), 8000, label);
      console.log(`OK      ${label} ->`, JSON.stringify(r).slice(0, 3000));
    } catch (e) {
      console.log(`HANG/ERR ${label} ->`, String(e.message || e).slice(0, 100));
      break;
    }
  }
  try { await browser.disconnect(); } catch (_) {}
  process.exit(0);
}

main().catch((e) => { console.error('probe error:', e); process.exit(2); });
