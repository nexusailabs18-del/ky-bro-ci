// M3 hard gate (readme.md SECTION 13): Runtime.evaluate, Console.enable, exception handling.
// 
// Usage:
//   npm install playwright-core@1.49.x   # no browser download needed
//   kyvelix --remote-debugging-port 9333 &
//   node m3-playwright-gate.js
const { chromium } = require('playwright-core');

(async () => {
  const browser = await chromium.connectOverCDP('http://127.0.0.1:9333');
  console.log('connected; version =', browser.version());

  // Create a page target
  const session = await browser.newBrowserCDPSession();
  const { targetId } = await session.send('Target.createTarget', { url: 'about:blank' });
  if (!targetId) throw new Error('no targetId returned');
  console.log('Target.createTarget ok:', targetId);

  // Attach to the target (flattened session)
  const { sessionId } = await session.send('Target.attachToTarget', { targetId, flatten: true });
  if (!sessionId) throw new Error('no sessionId returned');
  console.log('Target.attachToTarget ok (flatten):', sessionId);

  // Stock Playwright session for the page (routes commands with sessionId).
  const context = browser.contexts()[0] || await browser.newContext();
  const page = context.pages().find(p => true) || await context.newPage();
  const targetSession = await context.newCDPSession(page);

  // ---- Runtime.enable ----
  await targetSession.send('Runtime.enable');
  console.log('Runtime.enable ok');

  // ---- Runtime.evaluate: 1+1 ----
  const evalResult = await targetSession.send('Runtime.evaluate', {
    expression: '1 + 1',
    returnByValue: true,
    awaitPromise: true
  });
  if (!evalResult.result || evalResult.result.value !== 2) {
    throw new Error('Runtime.evaluate 1+1 failed: ' + JSON.stringify(evalResult));
  }
  console.log('Runtime.evaluate 1+1 ok:', evalResult.result.value);

  // ---- Console.enable ----
  await targetSession.send('Console.enable');
  console.log('Console.enable ok');

  // ---- Runtime.evaluate: console.log('hi') ----
  // Set up listener for Console.messageAdded
  let consoleMessageReceived = false;
  targetSession.on('Console.messageAdded', (msg) => {
    console.log('Console.messageAdded received:', JSON.stringify(msg));
    if (msg.message && msg.message.text && msg.message.text.includes('hi')) {
      consoleMessageReceived = true;
    }
  });

  await targetSession.send('Runtime.evaluate', {
    expression: "console.log('hi')",
    returnByValue: true,
    awaitPromise: true
  });

  // Wait a bit for the console message
  await new Promise(r => setTimeout(r, 100));
  if (!consoleMessageReceived) {
    throw new Error('Console.messageAdded not received for console.log("hi")');
  }
  console.log('Console.messageAdded ok');

  // ---- Runtime.evaluate: throw new Error("x") ----
  const throwResult = await targetSession.send('Runtime.evaluate', {
    expression: 'throw new Error("x")',
    returnByValue: true,
    awaitPromise: true
  });
  if (!throwResult.exceptionDetails) {
    throw new Error('Expected exceptionDetails for throw: ' + JSON.stringify(throwResult));
  }
  if (!throwResult.exceptionDetails.exception || throwResult.exceptionDetails.exception.description !== 'x') {
    throw new Error('Exception details mismatch: ' + JSON.stringify(throwResult.exceptionDetails));
  }
  console.log('Runtime.evaluate throw ok:', throwResult.exceptionDetails.exception.description);

  await browser.close?.();
  console.log('M3 GATE PASS');
  process.exit(0);
})().catch((e) => {
  console.error('M3 GATE FAIL:', e.message);
  process.exit(1);
});