// W56 smoke test — verify probe pattern against kyvelix on :9778
const { chromium } = require('playwright-core');

(async () => {
  const b = await chromium.connectOverCDP('http://127.0.0.1:9778');
  console.log('connected. version:', JSON.stringify(await b.version()));
  const s = await b.newBrowserCDPSession();
  const { targetId } = await s.send('Target.createTarget', { url: 'about:blank' });
  console.log('targetId', targetId);
  const { sessionId } = await s.send('Target.attachToTarget', { targetId, flatten: true });
  console.log('sessionId', sessionId);
  let events = 0;
  const seen = {};
  s.on('event', (e) => {
    events++;
    seen[e.method] = (seen[e.method] || 0) + 1;
    if (events <= 25) console.log('EV', e.method, JSON.stringify(e.params).slice(0, 160));
  });
  for (const [m, p] of [['Page.enable', {}], ['Network.enable', {}], ['Runtime.enable', {}], ['Log.enable', {}]]) {
    try { console.log(m, '=>', JSON.stringify(await s.send(m, p, { sessionId })).slice(0, 120)); }
    catch (e) { console.log(m, 'ERR', e.message); }
  }
  try { const nav = await s.send('Page.navigate', { url: 'http://example.com' }, { sessionId }); console.log('nav =>', JSON.stringify(nav).slice(0, 300)); }
  catch (e) { console.log('nav ERR', e.message); }
  await new Promise(r => setTimeout(r, 8000));
  console.log('events seen:', events, JSON.stringify(seen));
  try {
    const r = await s.send('Runtime.evaluate', {
      expression: 'JSON.stringify({t:document.title,n:document.getElementsByTagName("*").length,s:document.scripts.length,h:location.href,r:document.readyState})',
      returnByValue: true
    }, { sessionId });
    console.log('eval =>', JSON.stringify(r).slice(0, 600));
  } catch (e) { console.log('eval ERR', e.message); }
  await b.close();
  process.exit(0);
})().catch(e => { console.error('FATAL', e && e.message || e); process.exit(1); });
