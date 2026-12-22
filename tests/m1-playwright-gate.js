// M1 hard gate (readme.md SECTION 13): stock Playwright 1.49.x connects
// unchanged and Target.createTarget works.
//
// Usage:
//   npm install playwright-core@1.49.x   # no browser download needed
//   kyvelix --remote-debugging-port 9333 &
//   node m1-playwright-gate.js
const { chromium } = require('playwright-core');

(async () => {
  const browser = await chromium.connectOverCDP('http://127.0.0.1:9333');
  console.log('connected; version =', browser.version());

  const session = await browser.newBrowserCDPSession();
  const { product, protocolVersion } = await session.send('Browser.getVersion');
  if (!product.startsWith('Chrome/131.')) throw new Error('bad product: ' + product);
  console.log('Browser.getVersion ok:', product, 'protocol', protocolVersion);

  const { targetId } = await session.send('Target.createTarget', { url: 'about:blank' });
  if (!targetId) throw new Error('no targetId returned');
  console.log('Target.createTarget ok:', targetId);

  const { targetInfos } = await session.send('Target.getTargets');
  if (!targetInfos.some((t) => t.targetId === targetId)) throw new Error('target not listed');
  console.log('Target.getTargets ok:', targetInfos.length, 'target(s)');

  const { sessionId } = await session.send('Target.attachToTarget', { targetId, flatten: true });
  if (!sessionId) throw new Error('no sessionId returned');
  console.log('Target.attachToTarget ok (flatten):', sessionId);

  await browser.close?.();
  console.log('M1 GATE PASS');
  process.exit(0);
})().catch((e) => {
  console.error('M1 GATE FAIL:', e.message);
  process.exit(1);
});
