#!/usr/bin/env node
// Simple test to see what happens with target creation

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
  const browser = await puppeteer.connect({ browserURL: `http://127.0.0.1:${PORT}`, defaultViewport: { width: 800, height: 600 } });
  console.log('Connected');

  // Create a page
  const page = await browser.newPage();
  console.log('Page created');
  
  // Check targets
  const targets = await browser.targets();
  console.log('Targets:', targets.map(t => ({ id: t._targetId, type: t.type(), url: t.url() })));
  
  // Try to navigate
  try {
    await page.goto('data:text/html,<html><body><h1>test</h1></body></html>', { waitUntil: 'load', timeout: 30000 });
    console.log('Navigation succeeded');
  } catch (e) {
    console.log('Navigation failed:', e.message);
  }
  
  // Check targets again
  const targets2 = await browser.targets();
  console.log('Targets after nav:', targets2.map(t => ({ id: t._targetId, type: t.type(), url: t.url() })));
  
  await page.close();
  await browser.disconnect();
}

main().catch(e => { console.error('ERROR:', e.message); process.exit(2); });
