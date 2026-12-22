#!/usr/bin/env node
// KYVELIX-W71C — permanent probe: replicate the WPT runner's EXACT server+engine
// setup and CDP flow for a failing dom/ranges page, then dump the page state
// INSIDE the runner-context engine at harness completion.
//
// Why: wave-69 regressed 6 dom/ranges tests with "paras[0].firstChild is null"
// inside the runner while manual probes showed the page fine. This probe
// spawns the engine exactly like crates/testkit/src/wpt.rs start_server()
// (bash -c "ulimit -v 1048576; exec <bin> --remote-debugging-port <cdp>" with
// inherited env incl. KYVELIX_WPT_PORT/KYVELIX_WPT_CDP_PORT) and drives the
// same CDP message sequence (Runtime/Page/Log.enable -> createTarget ->
// attachToTarget flatten -> session Runtime.enable -> Page.navigate -> poll
// __kyvelix_results via Runtime.evaluate id=14), but ALSO captures the
// interleaved events the runner's poll loop discards (Runtime.exceptionThrown,
// Log.entryAdded, consoleAPICalled) and dumps deep window state at the end.
//
// Usage:
//   node tests/chrome-reference/w71c-ranges-probe.js --url http://127.0.0.1:9773/dom/ranges/Range-insertNode.html
// Env: WPT_ENGINE_BIN (default: /mnt/sharedata/worktrack/wpt-w69-engine-kyvelix),
//      PROBE_CDP_PORT (default 9776), KYVELIX_WPT_PORT (default 9773),
//      KYVELIX_WPT_CDP_PORT (default = PROBE_CDP_PORT).
// Requires the runner's fixture server already listening on KYVELIX_WPT_PORT
// (start a background `kyvelix-wpt --subset dom --filter ranges` run first).
'use strict';
const { spawn } = require('child_process');
const path = require('path');

const args = process.argv.slice(2);
function argValue(f, d) { const i = args.indexOf(f); return i >= 0 && args[i + 1] ? args[i + 1] : d; }
const URL_ = argValue('--url', 'http://127.0.0.1:9773/dom/ranges/Range-insertNode.html');
const ENGINE = process.env.WPT_ENGINE_BIN || '/mnt/sharedata/worktrack/wpt-w69-engine-kyvelix';
const CDP_PORT = parseInt(argValue('--cdp', process.env.PROBE_CDP_PORT || '9776'), 10);
const WPT_PORT = process.env.KYVELIX_WPT_PORT || '9773';

async function main() {
  // Spawn the engine EXACTLY like wpt.rs start_server(): bash -c with ulimit,
  // inherited env, --remote-debugging-port. Env additions mirror the runner:
  // KYVELIX_WPT_PORT (fixture) + KYVELIX_WPT_CDP_PORT (this engine's port).
  const env = { ...process.env, KYVELIX_WPT_PORT: WPT_PORT, KYVELIX_WPT_CDP_PORT: String(CDP_PORT) };
  const child = spawn('bash', ['-c', `ulimit -v 1048576; exec ${ENGINE} --remote-debugging-port ${CDP_PORT}`], {
    env, stdio: ['ignore', 'pipe', 'pipe'],
  });
  let wsUrl = null;
  const stderrBuf = [];
  child.stderr.on('data', d => stderrBuf.push(d));
  // Wait for "DevTools listening on ws://..." on stdout (runner's readiness gate).
  await new Promise((res, rej) => {
    const to = setTimeout(() => rej(new Error('engine boot timeout')), 10000);
    child.stdout.on('data', d => {
      // Match the runner: per-LINE scan for "DevTools listening on", then the
      // ws:// URL on THAT line (the INFO boot log also contains a bare
      // "ws://host:port" without the /devtools/browser/<id> path).
      for (const line of d.toString().split('\n')) {
        if (line.includes('DevTools listening on')) {
          const i = line.indexOf('ws://');
          if (i >= 0) { wsUrl = line.slice(i).trim().split(/\s+/)[0]; clearTimeout(to); res(); return; }
        }
      }
    });
  });
  console.log('ENGINE_WS:', wsUrl);

  const { WebSocket } = require(path.join(__dirname, '..', '..', 'node_modules', 'ws'));
  const ws = new WebSocket(wsUrl);
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
  let id = 0; const pend = new Map();
  const events = []; // interleaved events the runner discards
  ws.on('message', d => {
    const m = JSON.parse(d.toString());
    if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); return; }
    if (m.method) {
      if (m.method === 'Runtime.exceptionThrown' || m.method === 'Log.entryAdded' ||
          m.method === 'Runtime.consoleAPICalled' || m.method === 'Page.frameNavigated' ||
          m.method === 'Page.frameStartedLoading' || m.method === 'Page.frameStoppedLoading' ||
          m.method === 'Network.loadingFailed' || m.method === 'Network.requestWillBeSent') {
        events.push(JSON.stringify(m).slice(0, 600));
      }
    }
  });
  const send = (method, params = {}, sessionId) => new Promise((res, rej) => {
    const i = ++id; pend.set(i, res);
    ws.send(JSON.stringify({ id: i, method, params, ...(sessionId ? { sessionId } : {}) }));
    setTimeout(() => { if (pend.has(i)) { pend.delete(i); rej(new Error('timeout ' + method)); } }, 10000);
  });

  // --- exact runner sequence (wpt.rs run_test_via_cdp) ---
  await send('Runtime.enable'); await send('Page.enable'); await send('Log.enable');
  const { result: ct } = await send('Target.createTarget', { url: 'about:blank' });
  const { result: at } = await send('Target.attachToTarget', { targetId: ct.targetId, flatten: true });
  const sid = at.sessionId;
  await send('Runtime.enable', {}, sid);
  // Arm the prelude's own loadIntoDoc debug trace BEFORE navigating — the
  // fresh-window reset preserves __ky*-prefixed globals, so this survives
  // the navigation commit and every loadIntoDoc call logs via console.
  if (argValue('--dbgload', '1') === '1') {
    await send('Runtime.evaluate', { expression: 'globalThis.__kyDbgLoad = true; "armed"', returnByValue: true }, sid).catch(() => {});
  }
  // Wrap the frame host fns (keys are __ky*-prefixed, so the fresh-window
  // reset preserves the wrappers across the navigation commit) and log every
  // frame-context creation, nav fetch, and frame-document load.
  if (argValue('--wrap', '1') === '1') {
    const wrapExpr = `(function(){
      var log = function(m){ try { console.error('[W71C] ' + m); } catch(e){} };
      try {
        var origC = globalThis.__kyvelix_create_frame_context;
        globalThis.__kyvelix_create_frame_context = function(frameId){
          log('CREATEFRAME id=' + frameId);
          return origC.apply(this, arguments);
        };
      } catch(e){ log('wrap create err ' + e); }
      try {
        var origN = globalThis.__kyvelix_fetch_nav;
        globalThis.__kyvelix_fetch_nav = function(url){
          var r = origN.apply(this, arguments);
          try { log('FETCHNAV ' + url + ' -> ' + (r ? ('bodyLen=' + (r.body ? r.body.length : 0) + ' finalUrl=' + r.url + ' ct=' + r.contentType) : 'null')); } catch(e){}
          return r;
        };
      } catch(e){ log('wrap fetchnav err ' + e); }
      try {
        var origL = globalThis.__kyvelix_load_frame_document;
        globalThis.__kyvelix_load_frame_document = function(frameId, html, url, scripting, mime){
          log('LOADFRAME id=' + frameId + ' url=' + url + ' htmlLen=' + (html ? html.length : 'null') + ' head=' + (html ? String(html).slice(0,50).replace(/\\n/g,' ') : '') + ' scripting=' + scripting + ' mime=' + mime);
          var r = origL.apply(this, arguments);
          log('LOADFRAME-DONE id=' + frameId);
          return r;
        };
      } catch(e){ log('wrap load err ' + e); }
      return 'wrapped';
    })()`;
    const wr = await send('Runtime.evaluate', { expression: wrapExpr, returnByValue: true }, sid);
    console.log('WRAP:', wr.result && wr.result.result && wr.result.result.value);
  }
  // Navigate; wait for domContentEventFired like the runner (id 13).
  const navP = send('Page.navigate', { url: URL_ }, sid);
  let dcl = false;
  const navStart = Date.now();
  while (Date.now() - navStart < 30000) {
    await new Promise(r => setTimeout(r, 100));
    // peek: runner waits for the Page.domContentEventFired event; we approximate
    // by checking events array
    if (events.some(e => e.includes('Page.domContentEventFired'))) { dcl = true; break; }
    if (events.some(e => e.includes('"id":13') && e.includes('error'))) break;
  }
  await navP.catch(() => {});
  console.log('DCL_SEEN:', dcl);

  // Poll __kyvelix_results exactly like the runner (id=14, 200ms interval).
  const pollExpr = "JSON.stringify((typeof window.__kyvelix_results !== 'undefined') ? window.__kyvelix_results : null)";
  let harness = null;
  const pollStart = Date.now();
  while (Date.now() - pollStart < 45000) {
    const r = await send('Runtime.evaluate', { expression: pollExpr, returnByValue: true }, sid);
    const v = r.result && r.result.result && r.result.result.value;
    if (v) { try { harness = JSON.parse(v); } catch (_) {} }
    if (harness && harness.complete) break;
    await new Promise(r2 => setTimeout(r2, 200));
  }
  console.log('HARNESS:', harness ? `status=${harness.status} tests=${(harness.tests || []).length} complete=${harness.complete}` : 'NONE');
  if (harness && harness.tests) {
    const fails = harness.tests.filter(t => t.status !== 0);
    console.log('FAILING_SUBTESTS:', fails.length);
    for (const f of fails.slice(0, 5)) console.log('  FAIL:', JSON.stringify(f).slice(0, 300));
  }

  // --- deep page-state dump (top-level vars of classic scripts are on window) ---
  const dumpExpr = `JSON.stringify((function(){
    var out = {};
    try { out.scripts = Array.prototype.map.call(document.scripts, function(s){ return s.src || '(inline)'; }); } catch(e){ out.scripts = 'ERR '+e.message; }
    out.setupType = typeof setupRangeTests;
    out.parasType = typeof paras;
    try { out.paras0_firstChild = (typeof paras !== 'undefined' && paras[0]) ? (paras[0].firstChild ? paras[0].firstChild.nodeType + ':' + paras[0].firstChild.data.slice(0,10) : 'NULL') : 'no paras[0]'; } catch(e){ out.paras0_firstChild = 'ERR '+e.message; }
    try { out.testDiv = !!testDiv; out.testDivParent = testDiv && testDiv.parentNode ? testDiv.parentNode.nodeName : null; } catch(e){ out.testDiv='ERR '+e.message; }
    try {
      out.iframes = Array.prototype.map.call(document.querySelectorAll('iframe'), function(f){
        var cd = null;
        try { cd = f.contentDocument; } catch(e){ return 'XDOC ERR '+e.message; }
        var cw = null; try { cw = f.contentWindow; } catch(e) {}
        var cwd = null; try { cwd = cw && cw.document; } catch(e) {}
        return {
          src: f.src,
          hasCD: !!cd,
          docEl: cd ? (cd.documentElement ? cd.documentElement.nodeName : 'NULL') : null,
          body: cd && cd.body ? cd.body.childNodes.length : null,
          cdEqCwDoc: cd && cwd ? (cd === cwd) : 'n/a',
          frameDocEq_frameDoc: (function(){ try { return f._frameDoc === cwd; } catch(e){ return 'ERR'; } })(),
          cwDocEl: cwd ? (cwd.documentElement ? cwd.documentElement.nodeName : 'NULL') : 'no cwd',
          cwDocBody: cwd && cwd.body ? cwd.body.childNodes.length : null,
          cwDocKids: cwd ? cwd.childNodes.length : null,
          setupInFrame: (function(){ try { return typeof cw.setupRangeTests; } catch(e){ return 'ERR'; } })(),
          parasInFrame: (function(){ try { var p = cw.paras; return p ? (p[0] ? (p[0].firstChild ? 'text' : 'NULL') : 'no p0') : 'undef'; } catch(e){ return 'ERR '+e.message; } })(),
          paras0Parent: (function(){ try { var p = cw.paras; return p && p[0] && p[0].firstChild ? (p[0].firstChild.parentNode ? p[0].firstChild.parentNode.nodeName : 'no parent') : 'n/a'; } catch(e){ return 'ERR'; } })(),
          testDivInFrame: (function(){ try { return !!cw.testDiv; } catch(e){ return 'ERR'; } })(),
          testDivOwnerDocEqCwDoc: (function(){ try { return cw.testDiv ? (cw.testDiv.ownerDocument === cwd) : 'n/a'; } catch(e){ return 'ERR'; } })(),
          docElHTML: cd && cd.documentElement ? cd.documentElement.outerHTML.slice(0,150) : null,
          cwDocKidsDetail: cwd ? Array.prototype.map.call(cwd.childNodes, function(c){ return c.nodeType + ':' + c.nodeName; }) : null,
          cwDocUrl: cwd ? (cwd._url || null) : null,
          frameId: (function(){ try { return f._frameId || null; } catch(e){ return 'ERR'; } })(),
          isRealRealm: (function(){ try { return !!f._frameIsRealRealm; } catch(e){ return 'ERR'; } })(),
          cwLocation: (function(){ try { return cw.location ? cw.location.href : 'noloc'; } catch(e){ return 'ERR'; } })(),
          cwDocReadyState: cwd ? cwd.readyState : null,
        };
      });
    } catch(e){ out.iframes = 'ERR '+e.message; }
    try { out.referenceDoc_docEl = referenceDoc && referenceDoc.documentElement ? referenceDoc.documentElement.nodeName : 'NULL'; } catch(e){ out.referenceDoc_docEl = 'ERR '+e.message; }
    try { out.actualIframe_onload = typeof actualIframe.onload; } catch(e){ out.actualIframe_onload = 'ERR '+e.message; }
    out.location = location.href;
    out.readyState = document.readyState;
    return out;
  })())`;
  const dr = await send('Runtime.evaluate', { expression: dumpExpr, returnByValue: true }, sid);
  console.log('PAGESTATE:', dr.result && dr.result.result && dr.result.result.value);

  console.log('=== INTERLEAVED EVENTS (' + events.length + ') ===');
  const interesting = events.filter(e => /DBG|teardown|ERR|error|Error|cloneNode|exception/i.test(e));
  for (const e of interesting.slice(0, 120)) console.log('EV:', e);
  console.log('(total events:', events.length, ' interesting:', interesting.length, ')');

  try { await send('Target.closeTarget', { targetId: ct.targetId }); } catch (_) {}
  ws.close();
  child.kill('SIGKILL');
  if (stderrBuf.length) console.log('ENGINE_STDERR:', Buffer.concat(stderrBuf).toString().slice(0, 2000));
  process.exit(0);
}
main().catch(e => { console.error('PROBE ERROR:', e); process.exit(1); });
