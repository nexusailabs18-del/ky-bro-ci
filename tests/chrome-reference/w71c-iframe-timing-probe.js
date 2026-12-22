#!/usr/bin/env node
// KYVELIX-W71C — iframe src-set timing probe: does the frame document lose its
// <html> element when `iframe.src` is set from a PARSER-INSERTED script
// (mid-main-parse) vs from a timer (post-parse)?
//
// Navigates the probe engine to a data: URL page that creates an iframe and
// sets src either synchronously (mid-parse) or via setTimeout(0) (post-parse),
// then reports contentDocument.documentElement at element-load time and at the
// end. Usage:
//   node tests/chrome-reference/w71c-iframe-timing-probe.js [sync|async]
// Env: WPT_ENGINE_BIN, PROBE_CDP_PORT (default 9778), KYVELIX_WPT_PORT (9773),
//      IFRAME_URL (default http://127.0.0.1:9773/dom/ranges/Range-test-iframe.html)
'use strict';
const { spawn } = require('child_process');
const path = require('path');
const mode = process.argv[2] || 'sync';
const ENGINE = process.env.WPT_ENGINE_BIN || '/mnt/sharedata/worktrack/wpt-w69-engine-kyvelix';
const CDP_PORT = parseInt(process.env.PROBE_CDP_PORT || '9778', 10);
const WPT_PORT = process.env.KYVELIX_WPT_PORT || '9773';
const IFRAME_URL = process.env.IFRAME_URL || `http://127.0.0.1:${WPT_PORT}/dom/ranges/Range-test-iframe.html`;

const full = process.argv.includes('--full');
const scripts = full
  ? `<script src="http://127.0.0.1:${WPT_PORT}/resources/testharness.js"></script>
<script src="http://127.0.0.1:${WPT_PORT}/resources/testharnessreport.js"></script>
<script src="http://127.0.0.1:${WPT_PORT}/dom/common.js"></script>`
  : '';
const pageHtml = `<!doctype html><title>t</title>
${scripts}
<body><script>
${full ? 'try { testDiv.parentNode.removeChild(testDiv); } catch(e) { console.error("rmdiv " + e.message); }' : ''}
var f = document.createElement('iframe');
document.body.appendChild(f);
window.onloadResult = 'none';
f.onload = function() {
  try { window.onloadResult = 'docEl=' + (f.contentDocument && f.contentDocument.documentElement ? f.contentDocument.documentElement.nodeName : 'NULL') + ' kids=' + (f.contentDocument ? f.contentDocument.childNodes.length : -1); }
  catch(e) { window.onloadResult = 'ERR ' + e.message; }
};
${mode === 'sync' ? `f.src = ${JSON.stringify(IFRAME_URL)};` : `setTimeout(function(){ f.src = ${JSON.stringify(IFRAME_URL)}; }, 0);`}
</script></body>`;
const dataUrl = 'data:text/html;charset=utf-8,' + encodeURIComponent(pageHtml);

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
  const { WebSocket } = require(path.join(__dirname, '..', '..', 'node_modules', 'ws'));
  const ws = new WebSocket(wsUrl);
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
  let id = 0; const pend = new Map(); const events = [];
  ws.on('message', d => {
    const m = JSON.parse(d.toString());
    if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); return; }
    if (m.method) events.push(m);
  });
  const send = (method, params = {}, sessionId) => new Promise((res, rej) => {
    const i = ++id; pend.set(i, res);
    ws.send(JSON.stringify({ id: i, method, params, ...(sessionId ? { sessionId } : {}) }));
    setTimeout(() => { if (pend.has(i)) { pend.delete(i); rej(new Error('timeout ' + method)); } }, 10000);
  });
  await send('Runtime.enable'); await send('Page.enable'); await send('Log.enable');
  const { result: ct } = await send('Target.createTarget', { url: 'about:blank' });
  const { result: at } = await send('Target.attachToTarget', { targetId: ct.targetId, flatten: true });
  const sid = at.sessionId;
  await send('Runtime.enable', {}, sid);
  await send('Page.navigate', { url: dataUrl }, sid).catch(() => {});
  // wait for load-ish: poll for readyState complete + a beat for timers
  for (let i = 0; i < 100; i++) {
    await new Promise(r => setTimeout(r, 100));
    const r = await send('Runtime.evaluate', { expression: 'document.readyState', returnByValue: true }, sid).catch(() => null);
    if (r && r.result && r.result.result && r.result.result.value === 'complete') break;
  }
  await new Promise(r => setTimeout(r, 1500)); // let setTimeout(0) fire + frame load
  const r = await send('Runtime.evaluate', {
    expression: `JSON.stringify({mode:'${mode}', onloadResult: window.onloadResult, iframes: Array.prototype.map.call(document.querySelectorAll('iframe'), function(f){ var cd=null; try{cd=f.contentDocument;}catch(e){} return {src:f.src, docEl: cd&&cd.documentElement?cd.documentElement.nodeName:'NULL', kids: cd?cd.childNodes.length:-1, cwDocEl: (function(){try{var d=f.contentWindow.document; return d&&d.documentElement?d.documentElement.nodeName:'NULL';}catch(e){return 'ERR';}})(), paras: (function(){try{var p=f.contentWindow.paras; return p&&p[0]?(p[0].firstChild?'text':'NULL'):'nop0';}catch(e){return 'ERR';}})()}; })})`,
    returnByValue: true,
  }, sid);
  console.log('RESULT:', r.result && r.result.result && r.result.result.value);
  const errs = events.filter(e => e.method === 'Runtime.exceptionThrown' || (e.method === 'Runtime.consoleAPICalled'));
  for (const e of errs.slice(0, 10)) console.log('EV:', JSON.stringify(e).slice(0, 400));
  ws.close(); child.kill('SIGKILL'); process.exit(0);
}
main().catch(e => { console.error('PROBE ERROR:', e); process.exit(1); });
