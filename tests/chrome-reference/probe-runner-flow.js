// Replicates the WPT runner's exact CDP flow against a test page and dumps the
// resulting DOM state (debug probe for runner-vs-manual divergence).
'use strict';
const args = process.argv.slice(2);
function argValue(f, d) { const i = args.indexOf(f); return i >= 0 && args[i+1] ? args[i+1] : d; }
const CDP = argValue('--cdp', null);
const URL_ = argValue('--url', 'http://127.0.0.1:9502/dom/ranges/Range-insertNode.html');
if (!CDP) { console.error('usage: probe-runner-flow.js --cdp ws://... --url URL'); process.exit(2); }
async function main() {
  const { WebSocket } = require('ws');
  const ws = new WebSocket(CDP);
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
  let id = 0; const pend = new Map();
  ws.on('message', d => { const m = JSON.parse(d); if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); } });
  const send = (method, params = {}, sessionId) => new Promise(res => { const i = ++id; pend.set(i, res); ws.send(JSON.stringify({ id: i, method, params, ...(sessionId ? { sessionId } : {}) })); });
  await send('Runtime.enable'); await send('Page.enable'); await send('Log.enable');
  const { result: ct } = await send('Target.createTarget', { url: 'about:blank' });
  const { result: at } = await send('Target.attachToTarget', { targetId: ct.targetId, flatten: true });
  const sid = at.sessionId;
  await send('Page.navigate', { url: URL_ }, sid);
  // Poll continuously during load, exactly like the runner's results loop.
  const t0 = Date.now();
  while (Date.now() - t0 < 4000) {
    await send('Runtime.evaluate', { expression: 'JSON.stringify(window.__kyvelix_results && window.__kyvelix_results.status)', returnByValue: true }, sid).catch(() => {});
    await new Promise(r => setTimeout(r, 50));
  }
  const r = await send('Runtime.evaluate', { expression: `JSON.stringify({scripts: document.scripts.length, common: typeof setupRangeTests, bodyKids: document.body.childNodes.length, fc: (() => { try { setupRangeTests(); return !!paras[0].firstChild; } catch(e) { return 'ERR '+e.message; } })()})`, returnByValue: true }, sid);
  console.log('RUNNERFLOW:', JSON.stringify(r.result.result.value));
  ws.close();
}
main().catch(e => { console.error(e); process.exit(1); });
