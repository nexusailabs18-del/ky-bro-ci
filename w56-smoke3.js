// W56 smoke3 — debug event routing with registered raw session
const { chromium } = require('playwright-core');
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
(async () => {
  const b = await chromium.connectOverCDP('http://127.0.0.1:9779');
  const s = await b.newBrowserCDPSession();
  console.log('s._connection?', !!s._connection, 'createSession?', !!(s._connection && s._connection.createSession));
  const { targetId } = await s.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await s.send('Target.attachToTarget', { targetId, flatten: true });
  console.log('targetId', targetId, 'sessionId', sessionId);
  const conn = s._connection || b._connection;
  const raw = conn.createSession(sessionId);
  console.log('raw registered:', conn._sessions.has(sessionId));
  const seenS = {}, seenRaw = {};
  s.on('event', (e) => { seenS[e.method] = (seenS[e.method] || 0) + 1; });
  raw.on('Network.loadingFinished', () => { seenRaw['Network.loadingFinished'] = (seenRaw['Network.loadingFinished'] || 0) + 1; });
  raw.on('Network.responseReceived', (p) => { seenRaw['Network.responseReceived:' + p.type] = 1; if (p.type === 'Document') seenRaw.doc = { status: p.response.status, protocol: p.response.protocol, url: p.response.url }; });
  raw.on('Network.loadingFailed', (p) => { seenRaw['Network.loadingFailed'] = (seenRaw['Network.loadingFailed'] || 0) + 1; seenRaw.fail = p.errorText; });
  raw.on('Page.frameNavigated', () => { seenRaw['Page.frameNavigated'] = 1; });
  await s.send('Page.enable', {}, { sessionId });
  await s.send('Network.enable', {}, { sessionId });
  await s.send('Runtime.enable', {}, { sessionId });
  const nav = await s.send('Page.navigate', { url: 'http://example.com' }, { sessionId });
  console.log('nav', JSON.stringify(nav));
  await sleep(8000);
  console.log('seen on s:', JSON.stringify(seenS));
  console.log('seen on raw:', JSON.stringify(seenRaw));
  const r = await s.send('Runtime.evaluate', { expression: 'JSON.stringify({t:document.title,n:document.getElementsByTagName("*").length,h:location.href,r:document.readyState})', returnByValue: true }, { sessionId });
  console.log('eval full:', JSON.stringify(r).slice(0, 500));
  // also try eval via raw (proper sessionId)
  try {
    const r2 = await raw.send('Runtime.evaluate', { expression: '1+1', returnByValue: true });
    console.log('eval via raw:', JSON.stringify(r2).slice(0, 200));
  } catch (e) { console.log('eval via raw ERR', e.message); }
  await b.close();
  process.exit(0);
})().catch(e => { console.error('FATAL', e && e.stack || e); process.exit(1); });
