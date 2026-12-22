// W56 smoke2 — check Network.* event delivery
const { chromium } = require('playwright-core');
(async () => {
  const b = await chromium.connectOverCDP('http://127.0.0.1:9778');
  const s = await b.newBrowserCDPSession();
  const { targetId } = await s.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await s.send('Target.attachToTarget', { targetId, flatten: true });
  const seen = {};
  s.on('event', (e) => { seen[e.method] = (seen[e.method] || 0) + 1; });
  await s.send('Page.enable', {}, { sessionId });
  await s.send('Network.enable', {}, { sessionId });
  await s.send('Runtime.enable', {}, { sessionId });
  const nav = await s.send('Page.navigate', { url: 'http://example.com' }, { sessionId });
  console.log('nav', JSON.stringify(nav));
  await new Promise(r => setTimeout(r, 10000));
  console.log('ALL EVENTS:', JSON.stringify(seen, null, 0));
  // also try Network domain command
  try {
    const r = await s.send('Network.getCookies', {}, { sessionId });
    console.log('getCookies =>', JSON.stringify(r).slice(0, 200));
  } catch (e) { console.log('getCookies ERR', e.message); }
  await b.close();
  process.exit(0);
})().catch(e => { console.error('FATAL', e && e.message || e); process.exit(1); });
