// Probe: does Fetch.requestPaused arrive exactly once per navigation, and in
// what order relative to the Network.* events? (M4 gate regression probe for
// puppeteer's request interception.)
'use strict';
const args = process.argv.slice(2);
function argValue(flag, dflt) { const i = args.indexOf(flag); return i >= 0 && args[i+1] ? args[i+1] : dflt; }
const CDP = argValue('--cdp', null);
const URL_UNDER_TEST = argValue('--url', 'http://example.com');
if (!CDP) { console.error('usage: probe-intercept.js --cdp ws://... [--url URL]'); process.exit(2); }

async function main() {
  const { WebSocket } = require('ws');
  const ws = new WebSocket(CDP);
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
  let id = 0;
  const pending = new Map();
  const events = [];
  ws.on('message', (data) => {
    const msg = JSON.parse(data);
    if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg); pending.delete(msg.id); }
    else if (msg.method) events.push(msg.method);
  });
  const send = (method, params = {}, sessionId) => new Promise((res) => {
    const mid = ++id; pending.set(mid, res);
    ws.send(JSON.stringify({ id: mid, method, params, ...(sessionId ? { sessionId } : {}) }));
  });
  const { result: ver } = await send('Browser.getVersion');
  // Attach to a fresh page target.
  const { result: created } = await send('Target.createTarget', { url: 'about:blank' });
  const targetId = created.targetId;
  const page = { targetId };
  const { result: attached } = await send('Target.attachToTarget', { targetId: page.targetId, flatten: true });
  const sid = attached.sessionId;
  await send('Page.enable', {}, sid);
  await send('Network.enable', {}, sid);
  await send('Fetch.enable', {}, sid);
  const t0 = Date.now();
  // Intercept: continue every paused request (what the Puppeteer gate does).
  ws.on('message', (data) => {
    const msg = JSON.parse(data);
    if (msg.method === 'Fetch.requestPaused' && msg.sessionId) {
      ws.send(JSON.stringify({ id: ++id, method: 'Fetch.continueRequest', sessionId: msg.sessionId,
        params: { requestId: msg.params.requestId } }));
    }
  });
  await send('Page.navigate', { url: URL_UNDER_TEST }, sid);
  await new Promise(r => setTimeout(r, 4000));
  const paused = [];
  ws.on('message', (data) => {
    const msg = JSON.parse(data);
    if (msg.method === 'Fetch.requestPaused') paused.push(msg.params);
  });
  await new Promise(r => setTimeout(r, 500));
  console.log('requestPaused params:', JSON.stringify(paused, null, 1).slice(0, 900));
  const counts = {};
  for (const m of events) counts[m] = (counts[m] || 0) + 1;
  console.log('events:', JSON.stringify(counts, null, 1));
  const pausedIdx = events.map((m, i) => [m, i]).filter(([m]) => m === 'Fetch.requestPaused').map(([, i]) => i);
  console.log('requestPaused count:', pausedIdx.length);
  console.log('first 12 events:', events.slice(0, 12).join(' -> '));
  ws.close();
}
main().catch(e => { console.error(e); process.exit(1); });
