#!/usr/bin/env node
// Test WebSocket connection to a target

const puppeteer = require('puppeteer-core');

const PORT = 9555;

async function waitForEngine(port, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = null;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/version`);
      if (res.ok) return await res.json();
      lastErr = new Error(`HTTP ${res.status}`);
    } catch (e) {
      lastErr = e;
    }
    await new Promise(r => setTimeout(r, 100));
  }
  throw new Error(`engine did not answer on port ${port} within ${timeoutMs} ms: ${lastErr && lastErr.message}`);
}

async function main() {
  const version = await waitForEngine(PORT, 60000);
  console.log(`Engine ready: ${version.Browser || 'kyvelix'} (${version['Protocol-Version'] || '?'})`);
  
  // Create a target via HTTP
  const createRes = await fetch(`http://127.0.0.1:${PORT}/json/new?data:text/html,<html><body><h1>test</h1></body></html>`, { method: 'PUT' });
  const targetInfo = await createRes.json();
  console.log('Created target:', targetInfo);
  
  // Wait a bit
  await new Promise(r => setTimeout(r, 2000));
  
  // Check targets
  const listRes = await fetch(`http://127.0.0.1:${PORT}/json/list`);
  const targets = await listRes.json();
  console.log('Targets:', targets.map(t => ({ id: t.targetId, type: t.type, url: t.url, attached: t.attached })));
  
  // Try to connect via WebSocket
  const pageTarget = targets.find(t => t.type === 'page');
  if (pageTarget) {
    console.log('Connecting to:', pageTarget.webSocketDebuggerUrl);
    try {
      const browser = await puppeteer.connect({ browserURL: pageTarget.webSocketDebuggerUrl, defaultViewport: { width: 800, height: 600 } });
      console.log('Connected to page target');
      
      const pages = await browser.pages();
      console.log('Pages:', pages.length);
      
      if (pages.length > 0) {
        const page = pages[0];
        console.log('Page URL:', page.url());
        
        // Try to evaluate something
        const result = await page.evaluate(() => document.title);
        console.log('Page title:', result);
      }
      
      await browser.disconnect();
    } catch (e) {
      console.log('WebSocket connection failed:', e.message);
      console.log(e.stack);
    }
  }
}

main().catch(e => { console.error('ERROR:', e.message); console.error(e.stack); process.exit(2); });
